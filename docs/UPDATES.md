# Updates

Lighthouse updates itself with the Tauri updater (`src-tauri/src/updates.rs`). A build has an update channel only when it was made with one. Development builds and `installer.mjs` without `--release` have none, and Settings says so.

The Windows release channel reads [latest.json](https://github.com/Haruo4204/lighthouse-player/releases/latest/download/latest.json) from GitHub Releases.

## Moving from the public 0.1.0 installer

The 0.1.0 installer has no update channel. Users install the first signed
update-enabled version manually, over the existing install. It must keep the
same application identifier and data directory. Later versions can use
**Settings → Updates**. Publish the signed installer and update manifest at
the configured HTTPS endpoint.

## How it works

1. 25 seconds after start and then every six hours, Lighthouse reads the manifest, unless "Check for updates automatically" is off. "Check now" does it at once.
2. When the manifest names a newer version, Settings > Updates shows it with its notes. Nothing is downloaded until the viewer presses "Update and restart".
3. The installer is downloaded with progress. Its signature must fit the public key in the program **and** the version the manifest names. Otherwise it is thrown away.
4. The library is copied to `before-updates` in the data folder. The last three copies are kept.
5. The installer runs without questions and Lighthouse opens again.
6. The next start compares versions. It says "Updated from ...", or that the update was not installed and can be tried again.

The library, history and settings are not in the program folder, so the installer never touches them.

## Going back

The updater never installs an older version. To withdraw a bad release, publish the earlier code under a higher version number. If a library has to go back too, close Lighthouse and put the copy from `before-updates` in place of `cinema.db`.

## Once: make the signing key

Do this yourself, on a computer you trust. Keep the private key and its password in a password manager or an offline backup. **If the key is lost, installed copies can never be updated again. If it leaks, someone else can sign updates.** It must not be in this repository; the release script refuses a key that is.

```powershell
npx --yes @tauri-apps/cli@2.13.1 signer generate -w "$HOME\lighthouse-signing\lighthouse.key"
```

The `.pub` file is public and goes into the build.

## Each release

1. Raise the version in `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml`. They must agree.
2. Set the values below and run the script.

| Variable | What it is |
| --- | --- |
| `LIGHTHOUSE_UPDATE_ENDPOINT` | HTTPS address of `latest.json` |
| `LIGHTHOUSE_UPDATE_KEY` | Text of the `.pub` file |
| `LIGHTHOUSE_DOWNLOAD_BASE` | HTTPS folder the installer will be in |
| `TAURI_SIGNING_PRIVATE_KEY_PATH`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | The private key, outside the repository |
| `LIGHTHOUSE_RELEASE_NOTES` | Optional text file |

```powershell
node packaging/windows/installer.mjs --release --public --upstream-engine
```

3. Stage the installer, its `.sig`, and `latest.json` from `packaging/windows/out/installer-<version>/` on a draft release. Publish after all files are uploaded and verified. The installer verifies and fetches libmpv directly from its official upstream release when needed.

Changing the address later needs a release that carries the new one, published at the old address. A domain of your own avoids that.

## The manifest

```json
{
  "version": "0.2.0",
  "notes": "What changed",
  "pub_date": "2027-01-31T12:00:00Z",
  "platforms": {
    "windows-x86_64": { "signature": "text of the .sig file", "url": "https://..." }
  }
}
```

## Tested on 2026-12-31

With a development build, a local server, a throwaway key and a stand-in installer that only records that it was started:

| Case | Result |
| --- | --- |
| Server error, answer that is not a manifest | Says it could not check; nothing else changes |
| Same version | No update offered |
| Signed with another key, for another version, or without a version; file changed after signing | Refused, not run |
| Installer missing, connection lost halfway | Says so, not run |
| Good update | Library copied, installer started for an update, Lighthouse closed |
| Next start in the old version | Says the update was not installed |
| Next start in the new version | Says what it was updated from |

Not tested: a real installer replacing a real installation, and any real host.
