# Tauri + React + Typescript

This template should help get you started developing with Tauri, React and Typescript in Vite.

## Recommended IDE Setup

- [VS Code](https://code.visualstudio.com/) + [Tauri](https://marketplace.visualstudio.com/items?itemName=tauri-apps.tauri-vscode) + [rust-analyzer](https://marketplace.visualstudio.com/items?itemName=rust-lang.rust-analyzer)

## macOS code signing (local development)

Without a configured signing identity, `tauri-bundler` ships `Luna.app` carrying only the Rust
linker's automatic per-binary ad-hoc signature — this signature is not bound to the app's
`Info.plist`, changes on every rebuild, and macOS TCC (Screen Recording, etc.) cannot persist
permission grants against it across rebuilds.

To sign locally with a real, stable identity, export `APPLE_SIGNING_IDENTITY` (matching a
certificate already in your login keychain — check with
`security find-identity -v -p codesigning`) before building:

```sh
export APPLE_SIGNING_IDENTITY="Apple Development: <your name> (<TEAM_ID>)"
npm run tauri build
```

This is a machine-local environment variable, not a repo config value — it is intentionally
**not** hardcoded into `src-tauri/tauri.conf.json` (`bundle.macOS.signingIdentity`), since that
value is specific to whichever certificate is installed on the machine doing the build. An Apple
Development certificate (available for free in any Apple ID's Xcode-managed keychain — no paid
Apple Developer Program enrollment required) is sufficient for local development signing; it is
not suitable for notarized/Developer-ID distribution outside this machine.
