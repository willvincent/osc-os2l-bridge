#!/usr/bin/env python3
"""Log incoming OSC (UDP) to a JSONL file and echo a live summary.

usage: osc_capture.py PORT OUT.jsonl [--note "what I'm doing"]
Stdlib only. Each line: {t, from, address, types, args}. Bundles are flattened.
"""
import json, socket, struct, sys, time


def _str(b, i):
    j = b.index(b"\0", i)
    return b[i:j].decode("utf-8", "replace"), (j + 4) & ~3


def parse(b):
    if b.startswith(b"#bundle\0"):
        i, out = 16, []
        while i < len(b):
            n = struct.unpack_from(">i", b, i)[0]
            out += parse(b[i + 4 : i + 4 + n])
            i += 4 + n
        return out
    addr, i = _str(b, 0)
    tags, i = _str(b, i) if i < len(b) else (",", i)
    args = []
    for t in tags[1:]:
        if t == "i": args.append(struct.unpack_from(">i", b, i)[0]); i += 4
        elif t == "f": args.append(struct.unpack_from(">f", b, i)[0]); i += 4
        elif t == "h": args.append(struct.unpack_from(">q", b, i)[0]); i += 8
        elif t == "d": args.append(struct.unpack_from(">d", b, i)[0]); i += 8
        elif t == "s": s, i = _str(b, i); args.append(s)
        elif t == "b":
            n = struct.unpack_from(">i", b, i)[0]; args.append(b[i + 4 : i + 4 + n].hex()); i += 4 + ((n + 3) & ~3)
        elif t in "TFN": args.append({"T": True, "F": False, "N": None}[t])
        else: args.append(f"<unhandled type {t}>"); break  # shortcut: rare OSC types, add if djay uses them
    return [(addr, tags[1:], args)]


port, out = int(sys.argv[1]), sys.argv[2]
note = sys.argv[sys.argv.index("--note") + 1] if "--note" in sys.argv else None
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("0.0.0.0", port))
print(f"listening on UDP {port}, writing {out} (Ctrl-C to stop)")
n = 0
with open(out, "a") as f:
    if note:
        f.write(json.dumps({"t": time.time(), "note": note}) + "\n")
    try:
        while True:
            data, src = s.recvfrom(65535)
            t = time.time()
            try:
                msgs = parse(data)
            except Exception as e:
                msgs = [("<unparsed>", [], [data.hex(), str(e)])]
            for addr, types, args in msgs:
                f.write(json.dumps({"t": t, "from": src[0], "address": addr, "types": "".join(types), "args": args}) + "\n")
                n += 1
                print(f"{n:6d} {addr} {args}")
            f.flush()
    except KeyboardInterrupt:
        print(f"\n{n} messages captured")
