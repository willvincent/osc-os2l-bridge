#!/usr/bin/env python3
"""Mock OS2L lighting server: accept a DJ app's TCP connection and log what it sends.

usage: os2l_capture.py PORT OUT.jsonl [--note "what I'm doing"] [--advertise]
Stdlib only. Each line: {t, peer, raw, msgs}; raw is the received bytes decoded as text
(so framing is visible), msgs the JSON objects split out of it. --advertise registers
_os2l._tcp via macOS `dns-sd` so the DJ app can discover this server.
"""
import json, socket, subprocess, sys, threading, time

port, out = int(sys.argv[1]), sys.argv[2]
note = sys.argv[sys.argv.index("--note") + 1] if "--note" in sys.argv else None
lock, dec = threading.Lock(), json.JSONDecoder()


def split(text):
    msgs, i = [], 0
    while i < len(text):
        if text[i].isspace():
            i += 1
            continue
        try:
            obj, i = dec.raw_decode(text, i)
            msgs.append(obj)
        except ValueError:
            msgs.append({"_unparsed": text[i:]})  # shortcut: partial JSON split across reads is not reassembled
            break
    return msgs


def serve(conn, peer, f):
    print(f"connected: {peer}")
    with conn:
        while data := conn.recv(65536):
            text = data.decode("utf-8", "replace")
            rec = {"t": time.time(), "peer": peer[0], "raw": text, "msgs": split(text)}
            with lock:
                f.write(json.dumps(rec) + "\n")
                f.flush()
            print(text.strip()[:200])
    print(f"disconnected: {peer}")


srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("0.0.0.0", port))
srv.listen()
adv = None
if "--advertise" in sys.argv:
    adv = subprocess.Popen(["dns-sd", "-R", "osc-os2l-capture", "_os2l._tcp", ".", str(port)], stdout=subprocess.DEVNULL)
print(f"listening on TCP {port}, writing {out} (Ctrl-C to stop)")
with open(out, "a") as f:
    if note:
        f.write(json.dumps({"t": time.time(), "note": note}) + "\n")
    try:
        while True:
            conn, peer = srv.accept()
            threading.Thread(target=serve, args=(conn, peer, f), daemon=True).start()
    except KeyboardInterrupt:
        print("\nstopped")
    finally:
        if adv:
            adv.terminate()
