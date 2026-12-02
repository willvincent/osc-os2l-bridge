# Test data

Trimmed, redacted captures used by the unit tests. Raw captures live in `fixtures/` (gitignored).

- `osc/NN-*.jsonl` – djay Pro 6 OSC (UDP) traffic, one JSON object per line: `{t, address, types, args}`
  (`t` is seconds from the first kept message; the first line of each file is `{note}`).
  Steady-playback files (02, 03) keep one deck plus mixer messages. The others keep every non-periodic
  event plus about 0.75 s of the ~50 Hz position stream around it (0.35 s for 14), without `meter`
  and without idle decks 3/4.
- `os2l/subscribe_exchange.jsonl` – a real SoundSwitch ↔ VirtualDJ OS2L conversation: `{t_ms, dir, msg}`.
  Contains SoundSwitch's `subscribe` request, VirtualDJ's `subscribed` replies and some `beat` messages.
- Redaction: song title, artist, album and genre are replaced with fixed "Test …" strings; file paths with
  `/Users/USER/Music/Test Artist/Test Track.mp3`. Durations, BPMs and keys are unchanged.
