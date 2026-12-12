# Third-party notices

EaW Localisation Hub is licensed under GPL-2.0-only. It uses or redistributes the following third-party components under their respective licenses.

| Component | Purpose | License | Source |
| --- | --- | --- | --- |
| Node.js | Server container runtime | MIT and bundled third-party notices | <https://nodejs.org/> |
| Monaco Editor | Review editor | MIT | <https://github.com/microsoft/monaco-editor> |
| DOMPurify | HTML sanitization within Monaco | Apache-2.0 or MPL-2.0 | <https://github.com/cure53/DOMPurify> |
| nspell | Local Hunspell-compatible spelling engine | MIT | <https://github.com/wooorm/nspell> |
| dictionary-ru | Server-distributed Russian spelling dictionary for local Review checking | BSD-3-Clause | <https://github.com/wooorm/dictionaries/tree/main/dictionaries/ru> |
| spell-checker-js Russian word lists | Supplemental Russian word forms and surnames, distributed as a compact probabilistic index | MIT | <https://github.com/danakt/russian-words> |
| Yjs, lib0, isomorphic.js | Collaborative document model | MIT | package metadata in `node_modules` / `package-lock.json` |
| ws | WebSocket transport | MIT | <https://github.com/websockets/ws> |
| russh & russh-sftp | Native SSH/SFTP transport for Deployer | Apache-2.0 | <https://github.com/warp-tech/russh> |
| ssh2 and its dependencies | Legacy JS Deployer tests / dev fallback | MIT-compatible licenses recorded in package metadata | <https://github.com/mscdex/ssh2> |
| esbuild | Review web bundling | MIT | <https://github.com/evanw/esbuild> |
| windows-rs | Windows and COM bindings | MIT or Apache-2.0 | <https://github.com/microsoft/windows-rs> |
| webview2-com | Review Host COM bindings | MIT | <https://github.com/wravery/webview2-rs> |
| Microsoft WebView2 Loader | Statically linked Review Host bootstrapper | Microsoft WebView2 SDK license | <https://www.nuget.org/packages/Microsoft.Web.WebView2/License> |
| Caddy | Optional TLS reverse proxy Docker image | Apache-2.0 | <https://github.com/caddyserver/caddy> |

The distributable packages retain dependency license files. Neither the native Windows client (`eaw-agent.exe`, `eaw-hub.exe`, `EaWReview.exe`) nor the native Windows Deployer (`eaw-deployer.exe`) bundles Node.js. `package-lock.json` and `rust/Cargo.lock` record exact JavaScript and Rust dependency versions.

Microsoft WebView2 Runtime, GitHub Desktop, Git for Windows, Docker and Inno Setup are external prerequisites or build tools and are not relicensed by this project.
