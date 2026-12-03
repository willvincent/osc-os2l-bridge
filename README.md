# OSC to OS2L Bridge

A small macOS app that lets djay Pro 6 drive SoundSwitch. djay Pro 6 sends its playback state as OSC over UDP. SoundSwitch only listens to a few DJ programs over OS2L, a JSON-over-TCP protocol. The bridge translates between the two, so SoundSwitch treats djay as if it were VirtualDJ.

```
djay Pro 6 --OSC/UDP--> OSC to OS2L Bridge --OS2L/TCP--> SoundSwitch
                                                        (sees "VirtualDJ")
```

## What you get

- Beat-synced lighting from djay's bar, beat and phase.
- Scripted songs: the bridge tells SoundSwitch the file path of the loaded track, so SoundSwitch can match its script.
- 2 or 4 decks.
- Automatic reconnect if SoundSwitch is restarted.
- Automatic discovery of SoundSwitch on the network, so there is no port to type.

## Requirements

- macOS (Apple silicon build; there is no Windows or Linux app).
- djay Pro 6 with the pro features that unlock OSC.
- SoundSwitch.

## Setup

1. **Install and open the app.** Open the `.dmg`, drag the app to Applications, and start it. The build is not signed or notarized yet, see [Opening an unsigned build](#opening-an-unsigned-build).
2. **Set up OSC in djay Pro.** Open Settings > Advanced > OSC.
   - Turn on **Enable OSC**.
   - Set **IP address** to `127.0.0.1` if djay and the bridge run on the same Mac. Otherwise use the IP address of the Mac running the bridge (the bridge listens on all interfaces).
   - Set **Port** to match the bridge's OSC port (default `8000`; see Settings below). The two must be the same.
   - Make sure the **Status** row shows that djay is sending. Use the button in that row if it is not.
3. **Set up SoundSwitch.** Choose **VirtualDJ** as the DJ software. The bridge finds SoundSwitch automatically through Bonjour. SoundSwitch's port changes every time it launches, and the bridge follows it.
4. **Press Start** in the bridge.

### States

| State | Meaning |
| --- | --- |
| Stopped | Not running. |
| Searching for SoundSwitch | Looking for SoundSwitch on the network (auto-discover). Make sure SoundSwitch is running and set to VirtualDJ. |
| Connecting | Has an address (manual mode, or one that was found) and is opening the connection. |
| Connected | Talking to SoundSwitch. |
| Reconnecting | The connection dropped; the bridge is trying again and will pick up SoundSwitch's new port if it restarted. |

### Local Network permission

The first time you press Start, macOS asks whether the app may find and connect to devices on your local network. Allow it. Without it, discovery finds nothing. You can change this later in System Settings > Privacy & Security > Local Network.

### Opening an unsigned build

Until a notarized build exists, macOS Gatekeeper will refuse the first launch.

1. Try to open the app once, then dismiss the warning.
2. Open System Settings > Privacy & Security, scroll to the message about the app, and click **Open Anyway**.
3. Older route: right-click the app in Finder and choose **Open**.

## Scripted songs

SoundSwitch matches scripts by file path. djay only sends the track title, artist and duration over OSC, so the bridge looks the track up in djay's library database (read-only) and sends SoundSwitch the file path it finds. This works for local files. Tracks from streaming services have no local file, so they have no path and no script.

## Settings

| Setting | Default | Notes |
| --- | --- | --- |
| OSC listen port | 8000 | UDP port the bridge listens on. Must match the port in djay. |
| Decks | 4 | 2 or 4. |
| SoundSwitch (OS2L) | Auto-discover | **Auto-discover** finds SoundSwitch via Bonjour (`_os2l._tcp`). **Manual** takes `HOST:PORT`, for example `192.168.1.20:5000`. IPv6 goes in brackets, and a zone must be the numeric interface index, for example `[fe80::1%4]:5000`. |
| Service name filter | empty | Auto-discover only. Use only a service whose name contains this text (case-insensitive). If several services are found and no filter is set, one whose name starts with "SoundSwitch" is preferred. |
| djay library database | Automatic | Path to djay's `MediaLibrary.db`. Empty uses `~/Music/djay/djay Media Library.djayMediaLibrary/MediaLibrary.db`. |
| Start the bridge when the app opens | off | Auto-start. |

Settings are locked while the bridge is running; changes apply the next time you press Start. They are stored in `settings.json` in the app's config folder, which macOS derives from the bundle identifier `com.willvincent.osc-os2l-bridge`.

## Command line

`osc-os2l-bridge-cli` is the same bridge without the window.

```
osc-os2l-bridge-cli [--os2l HOST:PORT | [--service NAME]] [--osc-port 8000] [--decks 4] [--db PATH]
                    [--replay FILE.jsonl [--realtime]]
```

- `--os2l HOST:PORT` connects to a fixed address. Without it, SoundSwitch is discovered through Bonjour and followed across restarts.
- `--service NAME` (discovery only) uses only a service whose name contains NAME.
- `--osc-port` is the UDP port to listen on, on all interfaces (default 8000).
- `--decks` is the number of decks (default 4).
- `--db PATH` overrides the library database path.
- `--replay FILE.jsonl` feeds a recorded OSC capture (one JSON object per line with `t`, `address`, `types`, `args`) to SoundSwitch instead of listening on UDP. It waits up to 10 seconds for SoundSwitch to subscribe. By default it runs as fast as possible; add `--realtime` to keep the original timing.

Run it from a source checkout with `cargo run -p bridge --bin osc-os2l-bridge-cli -- --help`.

## Building from source

You need stable Rust and Node.

```
npm install
npx tauri dev       # run the app in development
npx tauri build     # release build: .app and .dmg under src-tauri/target/release/bundle
cargo test --workspace    # at the repo root: os2l, translator and bridge crates
cd src-tauri && cargo test
npm test            # frontend validators
```

The app icon is generated from `assets/app-icon.png`: `npx tauri icon assets/app-icon.png`.

## Troubleshooting

**Connected in the bridge, but SoundSwitch's DJ indicator is red.** This is SoundSwitch behavior that was observed, not something the bridge controls. In one setup the DJ-software indicator stayed red while SoundSwitch's Art-Net output was enabled and no receiver was running. It went green once a receiver (a visualizer) was running, or once Art-Net was disabled. SoundSwitch also has a separate hardware status indicator. If you see this, check your SoundSwitch output settings.

**Discovery finds nothing.** Check that the Local Network permission is allowed for the app, that both computers are on the same network, and that SoundSwitch is running with VirtualDJ selected. If it still finds nothing, switch to Manual and enter SoundSwitch's address and port.

**"Port 8000 already in use."** Another program (or a second copy of the bridge, or the CLI) is already listening on that UDP port. Close it, or change the port here and in djay.

**No file path found for a track.** The bridge could not match the track to exactly one local file. Typical reasons: the track is not in djay's library database, it comes from a streaming service (no local file), or title, artist and duration match several different files. The bridge also warns if the database file is not found; set its path in Settings.

**Does the bridge need access to my music?** It only opens djay's `MediaLibrary.db` read-only to look up file paths. It does not read or modify your audio files.

## How it works

- OS2L is JSON messages over TCP. SoundSwitch is the server; the bridge connects to it as a client. SoundSwitch subscribes to the values it wants, and the bridge answers those subscriptions and sends beat messages derived from djay's bar, beat and phase OSC.
- Known limits:
  - djay's section and TrackSense events are not forwarded, because SoundSwitch does not subscribe to them.
  - djay's library database format is undocumented and could change with a djay update.
  - djay OSC has no state dump on connect, so deck values appear only after the first updates arrive.

## License

MIT, see [LICENSE](LICENSE).

## Not affiliated

This project is independent. djay, Algoriddim, SoundSwitch, Onesixone, VirtualDJ and Atomix are trademarks of their respective owners.
