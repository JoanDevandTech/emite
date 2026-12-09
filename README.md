<p align="center">
  <img src="docs/icon.png" width="128" height="128" alt="Emite icon">
</p>

<h1 align="center">Emite</h1>

<p align="center">
  <b>Go live everywhere at once.</b><br>
  A fork of <a href="https://github.com/midudev/midulive">Midulive</a> that is being ported to Windows.
</p>

> Based on Midulive by midudev (https://github.com/midudev/midulive)

Emite is an independent fork maintained by [JoanDevandTech](https://github.com/JoanDevandTech). It is not the official Midulive and is not endorsed by its author. If you are on a Mac, use [Midulive](https://github.com/midudev/midulive).

## Status

Work in progress: today the code still builds and runs only on macOS, like the project it comes from. The Windows port goes in phases:

- [x] Fork with its own name, icon and CI
- [ ] Platform-neutral core: the code compiles on Windows and the UI opens
- [ ] Windows engine: Direct3D 11 compositor, screen capture, microphone, H.264 and AAC through Media Foundation, streaming
- [ ] The other sources: windows, system audio, camera, text, images, chat, video files
- [ ] Browser sources, background removal, installer

## Features

Inherited from Midulive:

- **Multistream** to YouTube, Twitch, Kick, Instagram, TikTok, X or any RTMP server. Encoded once, sent everywhere; a dropped destination reconnects on its own.
- **Horizontal and vertical at the same time**: a second 9:16 canvas with its own layout for TikTok, Instagram and YouTube Shorts.
- **Twitch and YouTube built in**: sign in and the stream key sets itself. Both chats in one panel, stream title and category without leaving the app, Twitch Enhanced Broadcasting.
- **Sources**: screen, window, camera, mic, images, video, text, countdowns, web pages and on-screen chat.
- **Camera background removal** without a green screen.
- **Recording** to MP4 straight from the stream, no second encode.
- **Built for long streams**: adaptive bitrate when your upload struggles, and cameras, mics and captures that recover by themselves.
- In **English and Spanish**.

## Build from source

Needs macOS 14 or later and a recent stable Rust (tested with 1.100).

```sh
git clone https://github.com/JoanDevandTech/emite && cd emite
cargo run --release
```

Signing in to Twitch or YouTube needs your own app credentials in `.env.local`: see [Development](docs/DEVELOPMENT.md#platform-credentials).

## Thanks

To [midudev](https://github.com/midudev) for writing Midulive and releasing it as free software, and to [OBS Studio](https://obsproject.com) and everyone who has built it over the years.

## License

Emite is free software under the [GNU GPL v3](LICENSE), with the [additional terms](NOTICE.md) of Midulive, which also apply to anything built from Emite:

- **Credit**: it must say *"Based on Midulive by midudev"* in its About window.
- **Name and icon**: "Midulive" and its icon are trademarks of midudev and are not used here. See [TRADEMARKS.md](TRADEMARKS.md).

Third-party notices are in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Platform logos are trademarks of their owners.
