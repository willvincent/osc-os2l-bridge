# OSC to OS2L Bridge on Windows

Lets djay Pro 6 drive SoundSwitch. Tested target: Windows 10 and 11, 64-bit.

## What's in this zip

- `OSC to OS2L Bridge_<version>_x64-setup.exe`: the installer.
- `INSTALL-WINDOWS.md`: this file.
- `User Manual.pdf`: the full user manual.

## 1. Install the app

1. Run the `-setup.exe`.
2. The installers are **unsigned**, so Windows SmartScreen shows "Windows protected your PC". Click **More info**, then **Run anyway**. If the zip was downloaded, you can instead right-click the zip > Properties > tick **Unblock** before extracting.
3. The app needs Microsoft Edge WebView2. It is already on Windows 11 and up-to-date Windows 10; the installer fetches it if missing.
4. On the first Start, Windows Defender Firewall asks whether to allow the app. Tick **Private networks** and allow. Without this, djay's OSC messages and SoundSwitch discovery may not get through.

## 2. Set up djay

In djay Pro 6 open Settings > Advanced > OSC (the menu may differ slightly on Windows). Turn on **Enable OSC**, set the IP address to `127.0.0.1` if djay and the bridge run on the same PC (otherwise the IP of the PC running the bridge), and set the Port to the bridge's OSC port (default `8000`). Check that djay's Status row shows it is sending.

## 3. Set up SoundSwitch

Choose **VirtualDJ** as the DJ software. In **Auto-discover** mode the bridge finds SoundSwitch on its own (no Bonjour install needed). If nothing is found, switch to **Manual** and enter SoundSwitch's `HOST:PORT`.

## 4. The djay library

Leave the "djay library database" setting empty. The bridge then reads `%USERPROFILE%\Music\djay\djay Media Library\MediaLibrary.db`. If your library lives elsewhere, set the full path to `MediaLibrary.db` in Settings > Connection. The bridge only reads this file.

## 5. MIDI lighting (optional, experimental on Windows)

Only needed for Settings > MIDI > "Send MIDI on section change". Windows programs cannot create a MIDI port themselves, so you create one with loopMIDI and the bridge sends to it.

1. Download and install **loopMIDI** from https://www.tobias-erichsen.de/software/loopmidi.html (check its page for licence terms). Restart the PC if the installer asks.
2. Open loopMIDI, type `OSC to OS2L Bridge` in the new-port name box (exactly, with those capitals and spaces) and click **+**.
3. **Keep loopMIDI running** (it can sit in the tray) whenever you use the bridge's MIDI feature. Closing it removes the port.
4. In the bridge, turn on Settings > MIDI > "Send MIDI on section change". If the port was missing when you did, create it, then save the MIDI settings again.
5. In SoundSwitch > Settings > MIDI, enable the input named `OSC to OS2L Bridge`.
6. Optional: to send to a hardware MIDI interface or another virtual port instead of loopMIDI, pick it in Settings > MIDI > **MIDI output** (loopMIDI is then not needed). A Wolfmix with the latest firmware is a USB MIDI device: connect it with a USB cable, press Refresh and pick it. Older firmware or controllers that are not USB MIDI devices need a MIDI interface or adapter.
7. Use Settings > MIDI > **Export SoundSwitch mapping** in the bridge and follow the on-screen steps (on Windows the SoundSwitch project folder is usually under Documents > SoundSwitch).

## Troubleshooting

- **Discovery finds nothing:** check the firewall rule (step 1.4), that both programs are on the same network, and that SoundSwitch is set to VirtualDJ. Otherwise use Manual.
- **"Library lookup" shows no match / no file path:** check the library path (step 4). Tracks streamed from a service have no local file and cannot be matched.
- **MIDI warning in the app:** the port named `OSC to OS2L Bridge` doesn't exist or loopMIDI isn't running; see step 5.
- **Settings are stored in** `%APPDATA%\com.willvincent.osc-os2l-bridge\settings.json`. Delete it to reset.
- **Uninstall:** Settings > Apps > OSC to OS2L Bridge. Settings survive an update or reinstall.
