# rumi rig TUI skeleton

Minimal `rumi`-styled TUI (`ratatui` + `crossterm`) wired directly in-process to `rig 0.47.2` + `rig-tools 0.47.2` and the local `magpie` gateway (`http://127.0.0.1:3425/v1`, Chat Completions).

Reuses `main`'s visual form and rendering pipeline:
- `src/theme.rs` & `src/tui/paint.rs` (palette, color fallback, CJK width/wrapping, scrollbar)
- `src/tui/` (single self-contained TUI module: `mod.rs`, `detail.rs`, `markdown.rs`, `md_text.rs`, `links.rs`, `glossary.rs`, `paint.rs` — full Markdown rendering, tables, code blocks, inline code, links, emoji stripping, hanging indents, CJK width/wrapping, scrollbar)
- Composer & quiet footer matching `main` (Dracula-purple `palette.rule` dividers, block cursor, `说点什么` placeholder, `/ 命令` with clickable `等你决定 N` / `在办 N` / `笔记 N` badges when non-zero)
- Inline 80ms `spotlight_spans` sweep (`正在思考中` / `正在调用 <tool>`) following the active turn
- Right-hand expandable detail panel (`src/tui/detail.rs`): 36/64 split with dimmed backdrop, reading `./tasks.json` and `./notes/` (fallback `~/.rumi/notes/`)
- Built-in `rig-tools`: `read`, `write`, `edit`, `search`, `list`, `delete`, `shell`

## Run

```bash
cargo run
```

Commands & controls:
- `/tasks` (`/t`): toggle tasks panel
- `/notes` (`/n`) / `/note <name>`: toggle notes panel or open a note directly
- `/help` (`/?`), `/clear`, `/exit` (`/quit`)
- Panel open (empty input): `↑`/`↓` select note, `Enter` open note, `←` back to list, `PgUp`/`PgDn`/wheel scroll, `Esc` close
- Chat: `Enter` send, `Shift/Alt+Enter` or `Ctrl+J` newline, `↑`/`↓` history, `PgUp`/`PgDn`/wheel scroll, `Ctrl+C` cancel turn or quit

Optional overrides:
```bash
export MAGPIE_BASE_URL="http://127.0.0.1:3425/v1"
export MAGPIE_MODEL="group/fastest-first"
export MAGPIE_API_KEY="..."
```
