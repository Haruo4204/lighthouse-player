# Build it yourself

You need 64-bit Windows, [Rust](https://rustup.rs) with the Visual Studio C++ build tools, and Node.js 22 or newer.

```powershell
npm --prefix ui ci
npm --prefix ui run build
cargo build -p lighthouse-tauri --features custom-protocol
```

The program is then `target/debug/lighthouse.exe`. For playback, `packaging/windows/Get-Libmpv.ps1 -Execute -Download` fetches the
reviewed `libmpv-2.dll`; put it beside the program. Set `LIGHTHOUSE_SAMPLE=1` to look around with made-up titles.

| | |
|---|---|
| Tests | `cargo test --workspace` |
| Installer | `node packaging/windows/installer.mjs --empty` |
| Tests that drive the real program | `node tests/desktop/playback.mjs`, see [tests/desktop](../tests/desktop/README.md) |

| Folder | What is in it |
|---|---|
| `crates/lighthouse-core` | Types and rules, without files or network |
| `crates/lighthouse-db` | The library in SQLite, migrations and backups |
| `crates/lighthouse-addon` | The extension protocol and safe fetching |
| `crates/lighthouse-metadata` | Catalogs, search, details and choosing a source |
| `crates/lighthouse-player` | Playback with libmpv |
| `src-tauri` | The desktop program around them |
| `ui` | The interface |

This is the current source without its earlier history. Some comments mention design notes that aren't published.

## How it is built

| Part | Made with |
|---|---|
| Program | Rust and Tauri 2, split into core, database, extensions, metadata and player |
| Interface | React 19, TypeScript, TanStack Query and Vite |
| Playback | libmpv, loaded as a separate library |
| Storage | SQLite on the computer |

Some of the parts I spent the most time on:

- **Glass interface.** One material for every panel, with animations that can turn round halfway.
- **Slow or broken services.** Each has its own time limit, saved answers are shown meanwhile, and one
  failing catalog doesn't hold up the others.
- **Testing.** More than 1,100 automated tests, and scripts that drive the real program through playback,
  stalled streams and updates.
