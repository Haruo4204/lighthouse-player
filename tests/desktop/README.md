# Desktop playback checks

These drive a real Lighthouse window through WebView2's debugging port, with a
local add-on and made-up videos. App data, videos, and logs go to
`target/desktop-tests`; your own library is never opened. The window is moved to
a second screen when there is one, and the volume is set to 0.

Needs Node 22+, Python 3, and ffmpeg on PATH. From the project folder:

    node tests/desktop/playback.mjs   # episodes, languages, fullscreen, fallback, autoplay
    node tests/desktop/stall.mjs      # a source that stops sending in the middle
    node tests/desktop/start.mjs      # time from Play to picture, also when providers misbehave
    node tests/desktop/updates.mjs    # signed updates; needs a development build and rustc

`LIGHTHOUSE_EXE` picks another build; the default is `target/debug/lighthouse.exe`.
