# Themes

A theme is the set of colors the interface uses.

## Built-in themes

| Name | Colors |
|---|---|
| `ansi` (default) | Your terminal's own sixteen colors. It follows whatever palette your terminal has, light or dark. |
| `dark` | Exact colors for a dark background. |
| `light` | Exact colors for a light background. |
| `high-contrast` | White text and colors that stand far apart, for a dark background. |

`/theme` lists the themes; `/theme dark` switches. Tau remembers the choice. A `theme` under
`[tui]` in `config.toml` is used at startup instead of the remembered one:

```toml
[tui]
theme = "dark"
```

## Your own theme

A theme is a TOML file whose name is the theme's name: `~/.tau/themes/ocean.toml` is the
theme `ocean`. It names a built-in theme to start from and the colors it changes:

```toml
base = "dark"

[colors]
accent = "#00aaff"
heading = "#7fdbff"
muted = "gray"
```

A color is `#rrggbb` or one of the terminal's color names: `black`, `red`, `green`, `yellow`,
`blue`, `magenta`, `cyan`, `gray`, `darkgray`, `lightred`, `lightgreen`, `lightyellow`,
`lightblue`, `lightmagenta`, `lightcyan`, `white`, and `default` for the terminal's own text
color.

| Color | Used for |
|---|---|
| `text` | Ordinary text. |
| `muted` | Hints, tool output, the footer. |
| `accent` | The prompt marker, the spinner, list borders. |
| `user` | Your messages. |
| `thinking` | The model's thinking. |
| `tool` | Tool calls. |
| `success`, `warning`, `error` | Outcomes and notices. |
| `heading`, `code`, `link` | Markdown headings, code, and links. |
| `border` | Rules, gutters, table lines. |
| `selection_background`, `selection_text` | The highlighted row of a list. |

A theme file with the name of a built-in theme replaces it. A file Tau cannot use (an unknown
color name, a typo in a key) is skipped, and the interface says what is wrong with it.

A project can bring themes in `.tau/themes/`. They are loaded only when you
[trust the project](project-trust.md).
