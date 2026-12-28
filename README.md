# rumi

Minimal `rumi`-styled TUI (`ratatui` + `crossterm`) wired directly in-process to `rig 0.47.1` + `rig-tools 0.47.1` and the local `magpie` gateway (`http://127.0.0.1:3425/v1`, Chat Completions).

## Architecture

- `src/main.rs` — CLI entry (`rumi` / `rumi update`), wires `rig` agent, `rig-tools`, and the lazy `mcp` gateway
- `src/theme.rs` — palette and terminal color fallback
- `src/update.rs` — self-update helper (parallel `git fetch` + release build, atomic binary swap)
- `src/tui/` — self-contained TUI module:
  - `mod.rs` — event loop, `TermGuard`, shared boundary helpers
  - `app.rs` — `UiState`, immutable-entry transcript render cache, keybindings, slash commands
  - `agent.rs` — streaming turn runner and `CallId`-matched tool state transitions
  - `view.rs` — transcript, composer, and footer hint bar rendering
  - `platform.rs` — macOS clipboard shortcut polling and local clock formatting
  - `detail.rs` / `detail_doc.rs` — expandable right-hand detail panel (36/64 split, dimmed backdrop, optional TOC sidebar, frontmatter stripping) reading `./tasks.json` and `./notes/` (fallback `~/.rumi/notes/`)
  - `markdown.rs` / `md_text.rs` / `links.rs` / `paint.rs` — Markdown rendering, adaptive table/card degradation, links, CJK width/wrapping, scrollbar
  - `clipboard.rs` — text/image clipboard paste with minimal PNG encoding

## Features

- Composer & quiet footer (`palette.rule` dividers, block cursor, `说点什么` placeholder, `/ 命令` with clickable `等你决定 N` / `在办 N` / `笔记 N` badges when non-zero)
- Inline grouped tool status with `CallId` matching and static left-aligned status line (`正在思考中` / `正在 <tool>`)
- Text & screenshot paste (`Ctrl/Alt/Super+V`, bracketed paste, macOS `Cmd+V` image fallback)
- Built-in `rig-tools`: `read`, `write`, `edit`, `search`, `list`, `delete`, `shell`
- Lazy MCP: servers from `~/.rumi/mcp.json` (`RUMI_MCP_CONFIG`) are not connected at startup; the model calls the `mcp` gateway tool with a `server` name to connect once and register that server's tools as `<server>__<tool>` (`tools` whitelist, `*` = all)

## Run

```bash
cargo run
```

Self-update from `origin/main`:

```bash
rumi update
```

Commands & controls:
- `/tasks` (`/t`): toggle tasks panel
- `/notes` (`/n`) / `/note <name>`: toggle notes panel or open a note directly
- `/update`: fetch, build release, and atomically replace binary in the background
- `/help` (`/?`), `/clear`, `/exit` (`/quit`)
- Panel open (empty input): `↑`/`↓` select note, `Enter` open note, `←` back to list, `PgUp`/`PgDn`/wheel scroll, `Esc` close
- Chat: `Enter` send, `Shift/Alt+Enter` or `Ctrl+J` newline, `↑`/`↓` history, `PgUp`/`PgDn`/wheel scroll, `Ctrl+C` cancel turn or quit, `Ctrl+D` quit when idle and empty

Optional overrides:
```bash
export MAGPIE_BASE_URL="http://127.0.0.1:3425/v1"
export MAGPIE_MODEL="group/fastest-first"
export MAGPIE_API_KEY="..."
```
