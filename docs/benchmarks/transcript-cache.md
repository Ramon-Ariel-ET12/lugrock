# Transcript render cache

The interface drew the whole session from scratch on every frame. A frame happens
on every harness event — once per streamed block delta — and on every 200 ms tick
while idle, so on a long session the same thousands of lines were re-wrapped and
re-allocated five times a second for no visible change.

## Method

```bash
cargo test -p agent-tui --lib measure_the_transcript_cache -- --ignored --nocapture
```

The test builds a 400-turn conversation (801 messages, 4 003 rendered lines at
120 columns) and times twenty `ui::transcript_lines` calls against twenty cache
reads. `--release`-equal in this case only for the ratio; the absolute numbers are
a debug build, so treat them as relative.

## Result

| Path | Per frame |
|---|---|
| Rebuild (before) | 72.4 ms |
| Cache hit (after) | 1.5 ms |

48× cheaper per frame, and the rebuild now happens only when the transcript, the
width, the design, the palette, the glyph pack, the notices, the instructions or
the landing state changes. The key is `app::TranscriptKey`; `AppState::refresh_transcript`
compares it once per draw, before anything borrows the state immutably.

## What the cache does not do

It does not virtualise: only the visible rows are *drawn*, but the whole line
vector is still materialised on a change. Suspending that would mean wrapping
per message with invalidation on width, design, palette and icons — four ways to
render stale content — for a cost that is now 1.5 ms of copy. The scaling problem
was the per-frame rebuild, and that is gone.

## Interpreting the numbers

`to_vec()` still copies the line vector per frame (the 1.5 ms). That is the
simplest correct thing: the widget consumes owned lines, and the cache must stay
usable for the next frame. Making it `Arc<[Line]>` would remove the copy; it was
not worth another public-shape change for a sixth of a millisecond per frame at
400 turns.
