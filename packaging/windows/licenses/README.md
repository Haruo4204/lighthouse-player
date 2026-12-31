# Vendored licence texts (staged into LICENSES/ by Build-Release.ps1)

| File | For | Source | SHA-256 |
|---|---|---|---|
| `LGPL-3.0.txt` | libmpv DLL as a whole (official mpv v0.42.0 LGPLv3 variant) | SPDX licence list, `LGPL-3.0-only.txt`, fetched 2026-12-28 from https://raw.githubusercontent.com/spdx/license-list-data/main/text/LGPL-3.0-only.txt | `996af0513df21f7496288951c41428a03c174e9e4a9d63665c57d670f845ccb1` |
| `GPL-3.0.txt` | LGPLv3 incorporates GPLv3 by reference — ship both | SPDX licence list, `GPL-3.0-only.txt`, fetched 2026-12-28 from https://raw.githubusercontent.com/spdx/license-list-data/main/text/GPL-3.0-only.txt | `fb981668c18a279e285fc4d83fba1e836cc84dd4daa73c9697d3cfd2d8aca6e0` |
| `OFL-1.1.txt` | Press Start 2P font embedded in the exe (SIL OFL 1.1, Reserved Font Name) | Byte-identical copy of `assets/fonts/OFL.txt` (Google Fonts provenance, see that folder's README) | `705960c3281a5765ecc0b59bd4ed7ca59eed165748076bc2fc3e8fdbfeb944b0` |

These texts alone do **not** discharge the libmpv obligations:
corresponding source for every copyleft component in the DLL, hosted
on the same host as the binary, plus a completed
`libmpv-provenance.json`, are still required before the DLL ships
(`docs/LICENSING.md` §3). No DLL is bundled in this repo.
