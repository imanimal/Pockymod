# Building Pockymod

You need Windows 10 or 11 (x64), Rust (stable) and Node 20 or newer.

```
npm install
npm run tauri dev      # the desktop app
npm run dev            # the UI alone in a browser, with demo data
```

[release.md](release.md) covers the installer. On Linux, Tauri also needs the WebKitGTK development packages.

## Tests

```
npm test                                               # UI tests
cargo test -p pocket-core                              # core tests
cargo test -p pocket-core --test live -- --ignored     # live checks against the Nexus API (no account needed)
cargo run -p pocket-core --example nexus_probe         # log the live mods() response shape
```

Sign in with Nexus needs the client ID Nexus issues on registration: `CLIENT_ID` in
`crates/pocket-core/src/nexus/oauth.rs`. While it is empty the app offers no sign-in and only browses. The client ID,
the OAuth endpoints, the callback address (`http://127.0.0.1:41477/callback`), and the API host are constants. Do not
add an environment variable, setting, or flag that changes any of them at run time, and do not add a way to use a
Nexus API key. [nexus/compliance.md](nexus/compliance.md) has the rules the sign-in code keeps to.

## Where things are

- `src/`: the React UI. It holds no Nexus or file logic.
- `crates/pocket-core`: Nexus client, cache, install and Cyberpunk logic in Rust.
- `src-tauri`: the Tauri 2 shell that exposes the core to the UI.
- `src/styles/pocket-os.css`: the base stylesheet, with bundled fonts. `src/styles/themes/` holds the Standard and Redline themes, `fx.css` the CRT layer.
- `design/reference/pocket.css`: the reference for token and component names.
- `marketplace/`: the themes and extensions listed in the app's Add-ons screen. [marketplace.md](marketplace.md) explains how to add yours.
- `docs/milestones`: what each milestone built, how to test it, and what isn't verified yet. Assumptions are in [assumptions.md](assumptions.md).
- `docs/nexus`: the live probe of the Nexus API, and [how the app follows Nexus's API policy](nexus/compliance.md).
