# Notes for coding agents

- Read `docs/ARCHITECTURE.md` before changing structure. It is the living design document.
- When a change alters what that file describes (a layer, a shared type, a session state or rule,
  the `Player` seam, the `players.toml` schema, config locations, CLI screens or log messages),
  update the matching section in the same commit.
- Keep the design rules in its §9: discriminated unions, pure transitions, derive don't store, one
  source per fact, model first.
- Before committing: `cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test` and
  `pnpm typecheck && pnpm test`.
- Tests use made-up sources only: `media.example.com` / `cdn.example.com` hosts, `192.0.2.x`
  addresses, made-up app names (`ExampleCast`), English titles. For a real file to play, use
  `scripts/make-sample.sh` (a generated test pattern), never real content.
- **No UI in this repo.** Screens, player controls, menus, key handling, styling and screen text
  live in the apps (a separate closed-source product; `packages/ui` there). Here: the protocol a screen uses (`ScreenAction`, the
  view's fields, `packages/protocol` types) and the session's reaction to it, nothing it draws.

## Linux prerequisites

`mise install` covers the toolchain, but linking needs `libc6-dev`, and the Tauri workspace
(castable-universal) additionally needs the GTK/webkit dev packages listed in its README's
"Linux extras". A missing `crtn.o` from `ld` is the symptom of the former. None of these gate
`cargo test` / `pnpm typecheck` in this repo — only native builds in the apps repo.
