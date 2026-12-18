# <img src="vue.png" width="36" align="absmiddle" alt=""> vue

A minimal Wayland PDF viewer in Rust with built-in bidirectional SyncTeX support (pairs with `vmacs` and `vex`).

## Install

Requires `libxkbcommon`, `poppler-utils` (`pdftoppm`, `pdfinfo`, `pdftotext`), and a Rust toolchain:

```sh
./install.sh
```

Installs `~/.local/bin/vue`, `~/.local/share/applications/vue.desktop`, and `~/.local/share/icons/hicolor/256x256/apps/vue.png`.

Run `vue [--] FILE.pdf` to open a document.
Use `-h` or `--help` for options and `-v` or `--version` for the version.

## Features

- **Fast & minimal:** Direct Wayland `wl_shm` rendering with HiDPI fractional scaling and client-side decoration fallback
- **Auto-reload on change:** Keeps the page and zoom when the PDF changes on disk
- **Built-in SyncTeX (zero `synctex` CLI required):**
  - **Forward search:** `vue --sync file.tex:42 doc.pdf` jumps an existing `vue` window to the target page and flashes a highlight over the line
  - **Inverse search:** `Ctrl+click` away from external links jumps the linked `vmacs` instance (or `--synctex-editor` command) straight to the source `.tex` line
- **Single-instance per PDF:** Re-running `vue doc.pdf` or `vue --sync ... doc.pdf` talks to the already-open window over a Unix socket instead of spawning duplicates
- **Clickable PDF links:** `Ctrl+click` opens external URLs and files via `xdg-open`, internal links jump to the target page/offset with back/forward history (`Alt+Left` / `Alt+Right` or mouse side buttons), and hovered links preview in the status bar
- **Async page prefetching, dark/invert mode (`i`), and text search (`/` or `C-s`)**
- Search highlights the current match in orange and other matches in yellow.
- Move the pointer to the right edge to reveal the scrollbar.
  Drag the bar or click the track to jump through the PDF.

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k`, `Up` / `Down`, `C-n` / `C-p`, Wheel | Scroll (advances page at top/bottom) |
| `Space` / `PgDn` / `n` / `C-v` | Next page (`n` moves to the next match during search) |
| `Bksp` / `PgUp` / `p` / `M-v` | Previous page |
| `g` / `G`, `:` or `M-g` | First / last / goto page |
| `+` / `-` / `Ctrl+Wheel` | Zoom in / out |
| `w` or `0` / `f` | Fit width / fit page |
| `/` or `C-s`, `n` / `N` | Search text, next / previous occurrence |
| `Esc` | Cancel the prompt or clear search highlights |
| `i` | Toggle dark/inverted mode |
| `r` | Reload PDF and SyncTeX |
| `Click` on link | Follow an internal PDF destination |
| `Alt+Left` / `Alt+Right` | Jump back / forward in link history (also mouse back/forward buttons) |
| `Ctrl+click` | Open an external URL or file, or jump to the source line elsewhere on the page |
| `q` / `C-q` | Quit |
