# Source of the playback library

The Windows installer obtains `libmpv-2.dll` directly from mpv's official 0.42.0 LGPL release and verifies the ZIP and DLL checksums. The library is unmodified and distributed by mpv under the
[GNU LGPL 3.0](https://www.gnu.org/licenses/lgpl-3.0.html). You may replace it with your own build:
it is a separate file in the program's folder. The first install requires internet access. When upgrading, the installer reuses the library if its checksum matches.

| Part | Exact source |
|---|---|
| The build as published | <https://github.com/mpv-player/mpv/releases/tag/v0.42.0> (`libmpv-v0.42.0-x86_64-w64-mingw32-lgpl.zip`) |
| mpv 0.42.0 | <https://github.com/mpv-player/mpv/tree/v0.42.0> |
| FFmpeg | <https://github.com/FFmpeg/FFmpeg/tree/baa68e68b34e2de912eb7e94342cebd2545f05ed> |
| Build scripts and settings | <https://github.com/mpv-player/mpv/blob/v0.42.0/.github/workflows/build.yml> |

SHA-256 of `libmpv-2.dll`: `94fb87247732c59915cd59808bc582e843a71c22214b7b6c1e5563aa8149cef4`

If a source is missing or a link stops working, open an issue on this page.
