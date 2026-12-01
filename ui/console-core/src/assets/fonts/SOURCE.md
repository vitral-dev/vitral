# Font source

| | |
|---|---|
| Package | `geist` (npm, Vercel in collaboration with basement.studio) |
| Version | 1.9.2 |
| Tarball | `https://registry.npmjs.org/geist/-/geist-1.9.2.tgz` |
| Tarball sha256 | `febc71ab4c9c06b9085f5e8be83847d91510dbef89b57fe8d45fce911a6ac271` |
| npm integrity | `sha512-UU1x2q5Khob0+i4csFvXk1Ki4DePdu7xISuXyEcj1tzQMg64oN7Kbuy4e5z5QhcUWbbvOMJNs3ZxYQqpsEMV3w==` |
| Licence | SIL Open Font License 1.1 (`package/LICENSE.txt`, copied unchanged as `OFL.txt`) |

Files copied unchanged from the tarball:

| File here | Path in the package | sha256 |
|---|---|---|
| `Geist-Variable.woff2` | `package/dist/fonts/geist-sans/Geist-Variable.woff2` | `3626eba547294501c8a4d662c7d9ea3b49734409a4c5a1ccf12fa86429b1687e` |
| `GeistMono-Variable.woff2` | `package/dist/fonts/geist-mono/GeistMono-Variable.woff2` | `5d93ee62680bbec1abc5405c2658311f9396f6f9a821ef8551ec463887e600d4` |
| `OFL.txt` | `package/LICENSE.txt` | `930853ee1daa68554d9e35c8a9175affb74f699fad9a5da6ee5ebe76379d9137` |

Both fonts are variable (`wght` 100–900, as declared in the package's `dist/sans.js` and `dist/mono.js`).

To check: `npm pack geist@1.9.2`, extract, and compare with `sha256sum`. `test/brand.test.ts` (in `ui/console-core`) checks the hashes in this table against the files.
