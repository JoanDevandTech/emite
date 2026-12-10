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

Emite runs on macOS, like the project it comes from, and now also on Windows 10 and 11, with its own installer.

- [x] Fork with its own name, icon and CI
- [x] Platform-neutral core: the code compiles on Windows and the UI opens
- [x] Windows engine: Direct3D 11 compositor, screen and window capture (Windows.Graphics.Capture), microphone and system audio without Emite's own sound (WASAPI process loopback), hardware H.264 and HEVC (Media Foundation, NVENC on NVIDIA), software H.264 on the CPU (Microsoft's Media Foundation encoder) and AAC, recording and RTMP streaming
- [x] The other sources: cameras (including DirectShow virtual cameras such as NVIDIA Broadcast and OBS Virtual Camera), text, images, chat, Twitch alerts, countdowns, video files
- [x] Camera background blur and removal without a green screen (Windows ML on the GPU), and GPU usage in the GPU panel
- [x] Browser sources (WebView2, with transparency)
- [x] Installer (Inno Setup, no admin rights needed) and the Emite icon on the executable, window and taskbar
- [ ] CPU and memory figures in the status bar (they read 0 on Windows)

### On Windows

What has been checked on a Windows 11 laptop (RTX 4060 + Radeon 680M):

- Composition on the GPU at 1080p60, with masks, borders and shadows.
- Recording to MP4 with NVENC (H.264 or HEVC) and AAC, with no dropped frames. With the software H.264 encoder, no dropped frames at 720p30 and 1080p30.
- Browser sources: a solid page, a transparent page over the scene and a real website.
- The installer: installs per user, shows up in Windows' installed apps with its uninstaller, and adds the shortcuts.
- Camera background blur and removal at about 10 % of the GPU for the whole app, while NVIDIA Broadcast needed 40 % or more for its blur alone. Blurring costs no more than plain camera: the blurred copy is made from the same small frame the person model reads.
- The release build opens as a normal window app, without a console.

Not tested yet: streaming to a live RTMP server (it uses the same encoder and audio as recording), and unplugging a DirectShow camera while it is in use.

Background removal (on which the blur builds), the GPU usage counters and browser sources are adapted from the Windows port by [DesiList753](https://github.com/DesiList753/midulive); the installer, the executable icon, process-loopback system audio and software H.264 from the one by [jonathanmanchego](https://github.com/jonathanmanchego/midulive). The person model is [MediaPipe Selfie Segmentation](https://github.com/google-ai-edge/mediapipe) (Apache 2.0), converted to ONNX by [onnx-community](https://huggingface.co/onnx-community/mediapipe_selfie_segmentation_landscape).

## Features

Inherited from Midulive:

- **Multistream** to YouTube, Twitch, Kick, Instagram, TikTok, X or any RTMP server. Encoded once, sent everywhere; a dropped destination reconnects on its own.
- **Horizontal and vertical at the same time**: a second 9:16 canvas with its own layout for TikTok, Instagram and YouTube Shorts.
- **Twitch and YouTube built in**: sign in and the stream key sets itself. Both chats in one panel, stream title and category without leaving the app, Twitch Enhanced Broadcasting.
- **Sources**: screen, window, camera, mic, images, video, text, countdowns, web pages and on-screen chat.
- **Camera background removal** without a green screen, and on Windows also **background blur**.
- **Recording** to MP4 straight from the stream, no second encode.
- **Built for long streams**: adaptive bitrate when your upload struggles, and cameras, mics and captures that recover by themselves.
- In **English and Spanish**.

## Build from source

Needs a recent stable Rust (tested with 1.100) and either:

- **macOS** 14 or later.
- **Windows** 10 or 11 with the MSVC toolchain: Visual Studio 2022 Build Tools with the C++ workload and the Windows 11 SDK. Background blur and removal need an up-to-date Windows 11 (Windows ML with ONNX opset 14); without it the camera is shown whole.

```sh
git clone https://github.com/JoanDevandTech/emite && cd emite
cargo run --release
```

On Windows, `scripts\package.ps1` builds the release and leaves in `dist\` a portable zip and, if [Inno Setup 6](https://jrsoftware.org/isinfo.php) is installed, an installer (`Emite-X.Y.Z-windows-x64-setup.exe`). Neither is signed, so SmartScreen warns the first time. Browser sources need the [WebView2 runtime](https://developer.microsoft.com/microsoft-edge/webview2/), already present on Windows 11.

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

Signing in to Twitch or YouTube needs your own app credentials in `.env.local`: see [Development](docs/DEVELOPMENT.md#platform-credentials).

## Thanks

To [midudev](https://github.com/midudev) for writing Midulive and releasing it as free software, and to [OBS Studio](https://obsproject.com) and everyone who has built it over the years.

## License

Emite is free software under the [GNU GPL v3](LICENSE), with the [additional terms](NOTICE.md) of Midulive, which also apply to anything built from Emite:

- **Credit**: it must say *"Based on Midulive by midudev"* in its About window.
- **Name and icon**: "Midulive" and its icon are trademarks of midudev and are not used here. See [TRADEMARKS.md](TRADEMARKS.md).

Third-party notices are in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Platform logos are trademarks of their owners.
