# Sample pages of the agent cursor preview

The preview in Settings → Agent cursor draws the cursor over these pictures.
We drew all of them in `pages.html`; they use no third-party image, and every
name in them is made up.

| File | Shows | Licence |
| --- | --- | --- |
| `form-empty.png`, `form-name.png`, `form-full.png` | A light form: empty, with a name, with a day | Apache-2.0, as this repository |
| `dash-off.png`, `dash-on.png` | A dark dashboard before and after a click | Apache-2.0, as this repository |
| `hills.png` | A drawn landscape | Apache-2.0, as this repository |
| `board-card.png`, `board-gap.png` | A board with and without the dragged card | Apache-2.0, as this repository |

Each is `pages.html#<name>` at 288 × 112 points and two pixels a point. To draw
one again:

```sh
chrome-headless-shell --headless --hide-scrollbars --force-device-scale-factor=2 \
  --window-size=288,112 --screenshot=hills.png "file://$PWD/pages.html#hills"
```

What the cursor acts on lies in the left 188 points, which the narrowest window
still shows. Its place in points is in `crates/shell/src/cursor_preview.rs`.
