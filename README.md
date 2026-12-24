# AntiSnipe

AntiSnipe adds an adjustable delay to your OBS stream, so stream snipers can't use your broadcast to find you. You can change the delay while you're live, without restarting the stream.

It's free, with no license key, no account and no usage tracking. It runs on Windows.

## Use it with OBS

1. [Download the installer](https://github.com/AntiSnipe/AntiSnipe/releases/latest), run it, then open AntiSnipe and click **Start console**.
2. In OBS, go to **Settings → Stream** and set **Service** to **Custom**.
3. Set **Server** to `rtmp://127.0.0.1:1936/live`.
4. Enter your usual Twitch stream key and start streaming.
5. In AntiSnipe, choose a delay preset and apply it when the buffer is ready.

To stream to YouTube, Kick or a custom RTMP server as well, add them under **Manage outputs**.

To show delay changes on stream, add `http://localhost:3737/overlay` to OBS as a browser source.

## Build it yourself

You need:

- [Rust](https://rustup.rs/) with the MSVC toolchain
- The Tauri CLI: `cargo install tauri-cli --version "^2" --locked`
- A Windows build of [FFmpeg](https://ffmpeg.org/download.html), version 7 or later. Put `ffmpeg.exe` in `src-tauri/resources/`. It isn't included in this repo, and the build fails without it.

Then:

```powershell
cd src-tauri
cargo tauri dev                     # run it
cargo test                          # run the backend tests
cargo tauri build --bundles nsis    # build the installer
```

The frontend is plain HTML, CSS and JavaScript, so there's no npm install. To work on the interface without the backend, run `node test/preview-server.cjs` and open `http://127.0.0.1:4178/?state=idle`.

## How it works

```
OBS → RTMP on port 1936 → delay buffer → FFmpeg → Twitch, YouTube, Kick, custom
```

| File | What it does |
|---|---|
| `src-tauri/src/rtmp.rs` | Receives the stream from OBS |
| `src-tauri/src/buffer.rs` | Holds the video and applies the delay |
| `src-tauri/src/ffmpeg.rs` | Sends the stream to each destination |
| `src-tauri/src/http_api.rs` | Local control API and OBS overlay on port 3737 |
| `src-tauri/src/main.rs` | App startup, window, tray and commands |
| `src/` | The interface |

### Local API

Other tools on the same PC can control the delay at `http://127.0.0.1:3737`:

| Request | What it does |
|---|---|
| `GET /delay` | Current delay in milliseconds |
| `POST /delay/arm` with `{"delayMs": 30000}` | Prepare a delay |
| `POST /delay/apply` | Apply the prepared delay |
| `POST /delay/skip` | Return to live |
| `GET /buffer/status` | How much video is buffered |

## Good to know

- Stream keys for added destinations are saved as plain text in `%APPDATA%\com.antisnipe.app\destinations.json`. Don't share that file.
- Port 1936 accepts connections from your local network, so a second PC can stream to AntiSnipe. The control API on port 3737 only accepts connections from the same PC.
- The app window loads its fonts from Google Fonts.

## Contributing

AntiSnipe is free and open to everyone. Feel free to fork it, open a pull request, or make your own updates.

## License

[MIT](LICENSE). FFmpeg is a separate project with its own license. If you share an installer that includes it, follow [FFmpeg's license terms](https://ffmpeg.org/legal.html) too.
