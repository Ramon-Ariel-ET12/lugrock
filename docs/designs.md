# Designs and components

The terminal frontend does not draw a conversation: it hands pieces to a
**design** and the design decides what they look like. Two designs ship
(`cards`, the default, and `claude`); `compact` lives in the composition binary
as a worked example of a design that replaces components, not just colours.

A design is an `Arc<dyn agent_tui::design::Design>`. Pick one with `--design` or
`HARNESS_DESIGN`:

```bash
own-harness                        # cards: the default
own-harness --design claude        # marker lines
own-harness --design compact       # the example in app/own-harness/src/designs.rs
```

## The rule the default design follows

The transcript mixes two kinds of row, and the shape says which is which:

| Row | Sent to the model? | Shape |
| --- | --- | --- |
| user message | yes | card |
| assistant answer | yes | card |
| tool call | yes (replayed as the assistant's `tool_calls`) | card |
| tool result | yes | card |
| reasoning | **no** — providers drop it from the replayed assistant message | filled band |
| attachment chip (`@path`) | no (the *content* rides inside the user message) | filled band |
| notice (`/reload`, `resumed …`) | no | filled band |
| local failure | no | filled band |

A card has three regions, and the interface fills the two it knows:

```text
╭ <glyph> bash ───────────────────────────╮   the title: what is speaking
│ $ rg -n "own-harness" --glob '!target'  │   header region: what was asked for
├─────────────────────────────────────────┤
│ 130                                     │   body: what came back
│ README.md:1:# own-harness               │
├─────────────────────────────────────────┤
│ ✔ done in 12 ms                         │   footer region: how it went
╰─────────────────────────────────────────╯
```

The title is the design's static caption unless the interface has a better one
(a tool call is titled `bash`, not `tool`); the header region is the input (the
command the agent wrote), the body is the output, and the footer is one dim
region after its own rule — `done in 4 ms` or `failed in 7 ms`. A region that
is absent leaves its rule out, so a plain message is its title, the text and the
bottom rule. A tool call and its result are one card: the call supplies the
header, the result the body and the footer, and the result message is not drawn
again.

A band is the same text on a `role::PANEL` fill with no frame, padded to the
transcript width so it reads as one surface; its footer, when it has one, is a
dim row under the body. `claude` is the marker-line reading of the same blocks
and paints no fills, so switching designs never changes what is in the
transcript — only what it looks like.

## What a design controls

| Hook | What it draws | Default |
| --- | --- | --- |
| `render(&BlockView, &mut Vec<Line>)` | one conversation block (user, agent, thinking, tool call, result, error, notice, …) | a card when the style is framed, a filled band when it has a background, a marker line otherwise |
| `style(&str) -> Option<&BlockStyle>` | the style of one block kind: framed or not, caption, indent, body role, background | built-in specs |
| `surfaces() -> Surfaces` | whether the prompt box and the completion popup are framed | per design |
| `input(&InputView) -> Option<Field>` | the prompt line itself | boxed (3 rows) or plain (1 row) prompt |
| `completion(&CompletionView) -> Option<Popup>` | the completion popup — commands, skill names, `@paths` | the built-in list |

Returning `None` from `input`/`completion` means "use the built-in", so a design
only implements what it wants to change. `render` already covers **messages**;
`input` and `completion` cover the **prompt** and the **modal**.

## The views

```rust
pub struct DesignContext<'a> { pub width: usize, pub height: usize,
                               pub palette: &'a ColorPalette, pub icons: IconPack }

pub struct InputView<'a> { pub ctx: DesignContext<'a>, pub text: &'a str,
                           pub cursor: usize, pub running: bool }

pub struct Field { pub lines: Vec<Line<'static>>, pub cursor: Option<(u16, u16)> }

pub struct CompletionView<'a> { pub ctx: DesignContext<'a>, pub label: &'a str,
                                pub rows: Vec<CompletionRow<'a>>, pub hidden: usize }

pub struct CompletionRow<'a> { pub value: &'a str, pub hint: Option<&'a str>,
                               pub selected: bool }

pub struct Popup { pub width: u16, pub lines: Vec<Line<'static>> }
```

`BlockStyle` is the data a design can set per block kind:

```rust
BlockStyle::card("tool")        // rounded frame, caption in the top border
    .body(role::TEXT)           // repaint the body
    .indented(2)                // nest a result under its call
    .filled(role::PANEL)        // paint every cell (a band)

BlockStyle::marker().filled(role::PANEL)   // a band with no frame
```

The interface owns matching, ordering, the selection index, scrolling, and the
geometry it hands you, so a design never re-implements the menu logic — it only
decides what the rows look like. `Popup.width` is clamped to the screen, and the
popup is placed directly above the prompt.

Widths are **terminal columns**, not characters: use `agent_tui::layout::columns`
(and `wrap`, `pad_to`) or a CJK glyph or emoji will push a wall one cell out.

## A complete design (the shipped example)

`app/own-harness/src/designs.rs` keeps the spec design's message rendering and
replaces the prompt and the popup:

```rust
#[derive(Debug)]
pub struct Compact { base: SpecDesign }

impl Design for Compact {
    fn id(&self) -> &str { self.base.id() }
    fn name(&self) -> &str { self.base.name() }
    fn description(&self) -> &str { self.base.description() }
    fn blocks(&self) -> Vec<&str> { self.base.blocks() }
    fn style(&self, kind: &str) -> Option<&BlockStyle> { self.base.style(kind) }

    fn surfaces(&self) -> Surfaces {
        Surfaces { input: Border::None, completion: Border::None }
    }

    // `> text`, one row, caret after the text.
    fn input(&self, view: &InputView<'_>) -> Option<Field> {
        let prefix = "> ";
        let head: String = view.text.chars().take(view.cursor).collect();
        let column = columns(prefix) + columns(&head);
        Some(Field {
            lines: vec![Line::from(vec![
                Span::styled(prefix, Style::default().fg(view.ctx.palette.color(palette::role::PRIMARY))),
                Span::styled(view.text.to_string(), Style::default().fg(view.ctx.palette.color(palette::role::TEXT))),
            ])],
            cursor: Some((u16::try_from(column).unwrap_or(u16::MAX), 0)),
        })
    }

    // One highlighted row and a counter, instead of a list.
    fn completion(&self, view: &CompletionView<'_>) -> Option<Popup> {
        let row = view.rows.iter().find(|row| row.selected)?;
        Some(Popup {
            width: u16::try_from(view.ctx.width).unwrap_or(u16::MAX),
            lines: vec![Line::from(format!("› {}  {}", row.value, row.hint.unwrap_or("")))],
        })
    }
}
```

Register it where the binary resolves designs:

```rust
let design = agent_tui::design::from_name(name)
    .or_else(|| designs::from_name(name))
    .with_context(|| "unknown design")?;
```

Any crate can do the same: depend on `agent-tui`, implement `Design`, and pass
`Arc<dyn Design>` to `TuiConfig::design`. `agent-tui` re-exports `ratatui`
(`agent_tui::ratatui`), so a design crate does not pin its own version.

## Drills

| Piece | Role you probably want |
| --- | --- |
| user message | `role::USER` |
| assistant message | `role::TEXT` (designs keep bodies neutral) |
| reasoning | `role::THINKING` |
| tool call | `role::tool(name)` |
| tool result | `role::TEXT`, indented under the call |
| error | `role::ERROR` |
| notice | `role::MUTED` |
| a band behind a local-only row | `role::PANEL` (a fill, not a text color) |
| prompt marker | `role::PRIMARY` |
| prompt box | `role::BORDER` |
| selection | `Style::default().add_modifier(Modifier::BOLD)` or a background from `role::ACCENT` |

Roles are open strings and resolve through a dotted fallback chain
(`tool.read` → `tool` → `text`), so a design may ask for a role a palette does not
define yet. See [`docs/skills.md`](skills.md) for the same palette rules in the
claude/cards designs.

## Testing a design

```rust
#[test]
fn the_prompt_is_one_bare_line() {
    let design = Compact::new();
    let palette = ColorPalette::default_dark();
    let view = InputView {
        ctx: DesignContext { width: 80, height: 1, palette: &palette, icons: IconPack::Ascii },
        text: "hello", cursor: 3, running: false,
    };
    let field = design.input(&view).expect("a prompt line");
    assert_eq!(field.cursor, Some((5, 0)));
}
```

Render tests go through `TestBackend` (`agent_tui::AgentTui` tests use
`render_ascii`) so assertions never depend on a Nerd Font being installed.
