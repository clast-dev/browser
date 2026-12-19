# Agent cursor

When an agent uses pointer input in a hosted tab,
the shell shows its
pointer over the page: a small arrow of clear, slightly blue glass.
It glides to where the
pointer goes, dips while the button is down, lets a ring go on release and
outlines the element the pointer acts in.

The cursor is chrome, not page content. It is drawn in its own view above the
page, so the page cannot see or change it, clicks pass through it to the page,
and screenshots never contain it. It fades in where it first appears and glides
from one target to the next, also between consecutive ref actions. It fades
out when a person takes the tab over and when the page navigates to another
document, and goes away at once when the tab's view leaves the window (another
tab is selected, the tab sleeps or closes). With Reduce Motion on, it jumps
to each target instead of gliding and still fades in and out.

By default, `click`, `type`, `fill`, `press`, `select_option`, `upload` and
`paste` with a ref also show the cursor. It briefly aims at the element's centre
and outlines the target before the action. A click dips and releases the
cursor. If the centre cannot be located on screen, the action runs as usual.

Set `cursor_ref_actions = "off"` under `[view]` in `settings.toml`, or run
`clast-browser config set view.cursor_ref_actions off`. The next ref action
skips the cursor and glide wait. Pointer input continues to show the cursor.
Use `on` to turn ref cues back on without restarting the shell.

## Preview

Settings → Agent cursor shows four sample pages, light, dark, busy and plain,
each with one cursor that repeats an action: type and fill, click, move, drag.
They use the renderer and the timeline of the live cursor, and no page or tab.
A real page has one cursor too, and all cursors share these settings.

Moving a motion slider takes the pages to the part it changes. Click or drag on
a page to put its cursor somewhere; Play lets it go on. With Reduce Motion on,
the pages stand still. Nothing is drawn while the section is not on screen. The
Move page stands for a page eight times as wide, so a glide takes as long as
across a real one. In a window lower than 600 points the pages scroll away with
the settings.

The pages are our own drawings; `crates/shell/assets/cursor-preview/README.md`
lists them with their licence.

## Settings file

Every value of the cursor's look and motion can be changed without a rebuild.
The shell reads

```
<state directory>/agent-cursor.json
```

next to `shell-sidebar`. The state directory is the service's
(`CLAST_BROWSER_STATE_DIR`, or the default the shell and the CLI share).

- The file is optional. Without it the defaults below apply.
- The shell re-reads it within half a second of a change while a cursor is
  shown, and when the next cursor appears. No restart is needed.
- A missing key keeps its default. Unknown keys are ignored, so the design
  lab's "Copy settings" output pastes in as it is, `"design"` included.
- A number outside its range is clamped to it.
- A file that is not valid JSON, or has a value of the wrong type, changes
  nothing: the shell writes one line to standard error and keeps the last
  good settings. Deleting the file brings the defaults back.

The defaults are the approved "merge5" design:

```json
{
	"glass": {
		"refraction": 3.4,
		"bevel": 6.0,
		"frost": 0.5,
		"density": 0.5,
		"haze": 0.13,
		"edge": 0.12,
		"rim": 1.35
	},
	"colour": { "tint": "#8ccaff", "colour": 0.38, "saturation": 1.05 },
	"light": {
		"light_angle": -122.0,
		"specular": 0.35,
		"spec_width": 2.8,
		"shade": 0.5,
		"caustic": 0.6,
		"glint": 0.19
	},
	"visibility": {
		"opacity": 1.0,
		"size_px": 26.0,
		"shadow": 0.16,
		"shadow_blur": 1.5,
		"shadow_offset": 1.0,
		"adapt": 1.0,
		"lift": 0.18,
		"clear": 0.75,
		"veil": 0.3,
		"dark_lift": 0.125
	},
	"motion": {
		"idle": 1.0,
		"idle_speed": 1.0,
		"drift": 0.6,
		"ripple_bend": 0.6,
		"ripple_hug": 0.75,
		"ripple_size": 4.0,
		"ripple_time": 0.4,
		"ripple_width": 3.0,
		"ripple_strength": 0.085,
		"ripple_center": 0.0,
		"press_dip": 0.07,
		"glide_min": 0.14,
		"glide_speed": 2200.0,
		"glide_max": 0.4,
		"drag_step": 0.08,
		"dip_in": 0.07,
		"dip_out": 0.2,
		"fade_in": 0.12,
		"fade_out": 0.15,
		"outline_hold": 0.6,
		"outline_fade": 0.3,
		"idle_rest": 1.0,
		"idle_ease": 0.4
	}
}
```

### Keys

"u" is a cursor unit: 1/26 of the cursor's box, one point at the default size.

| Group        | Key               | Range       | What it changes                                         |
| ------------ | ----------------- | ----------- | ------------------------------------------------------- |
| `glass`      | `refraction`      | 0 to 8      | How far the rim bends the page inward (u)               |
|              | `bevel`           | 0.5 to 7    | Width of the curved profile (u)                         |
|              | `frost`           | 0 to 4      | Blur of the page under the rim (u)                      |
|              | `density`         | 0 to 2.5    | Absorption: the glass's colour over a light page        |
|              | `haze`            | 0 to 1      | Scatter: the glass's presence over a dark page          |
|              | `edge`            | 0 to 0.4    | Extra darkening in the last unit before the rim         |
|              | `rim`             | 0 to 2.5    | Extra absorption and scatter toward the rim             |
| `colour`     | `tint`            | `"#rrggbb"` | The glass's colour                                      |
|              | `colour`          | 0 to 1      | Tint strength: 0 is neutral smoke, 1 the full tint      |
|              | `saturation`      | 0 to 2      | Saturation of the page seen through the glass           |
| `light`      | `light_angle`     | -180 to 180 | Where the light comes from, in degrees (y points down)  |
|              | `specular`        | 0 to 2      | Rim highlight                                           |
|              | `spec_width`      | 0.2 to 4    | How far the rim highlight feathers inward (u)           |
|              | `shade`           | 0 to 2      | Density on the flank facing the light                   |
|              | `caustic`         | 0 to 2      | Glow on the far side                                    |
|              | `glint`           | 0 to 0.6    | Soft light along the lit shoulder                       |
| `visibility` | `opacity`         | 0 to 1      | Opacity of the whole cursor                             |
|              | `size_px`         | 14 to 48    | The cursor's box, in points                             |
|              | `shadow`          | 0 to 0.8    | Shadow strength                                         |
|              | `shadow_blur`     | 0.1 to 5    | Shadow blur (u)                                         |
|              | `shadow_offset`   | 0 to 4      | Shadow offset away from the light (u)                   |
|              | `adapt`           | 0 to 1      | 0 keeps one fixed look, 1 follows the page's brightness |
|              | `lift`            | 0 to 0.6    | Lift of the body over a saturated page                  |
|              | `clear`           | 0 to 1      | How much the middle clears over a light page            |
|              | `veil`            | 0 to 1      | Lifts dark text under the glass toward the page's tone  |
|              | `dark_lift`       | 0 to 0.6    | Lift of the body over a mid-grey or dark page           |
| `motion`     | `idle`            | 0 to 3      | Idle breathing; 0 holds still                           |
|              | `idle_speed`      | 0.1 to 3    | Speed of the idle cycle (1 is four seconds)             |
|              | `drift`           | 0 to 1.5    | Idle sway of what the glass shows (u)                   |
|              | `ripple_bend`     | 0 to 2      | How much the click's ring bends the page                |
|              | `ripple_hug`      | 0 to 1      | How much the body swells before the ring leaves it      |
|              | `ripple_size`     | 2 to 20     | How far the ring travels past the body (u)              |
|              | `ripple_time`     | 0.2 to 1.5  | The ring's lifetime, in seconds                         |
|              | `ripple_width`    | 0.3 to 4    | The ring's width (u)                                    |
|              | `ripple_strength` | 0 to 1.5    | The ring's strength                                     |
|              | `ripple_center`   | 0 to 1      | Where the ring is centred: 0 the body, 1 the tip        |
|              | `press_dip`       | 0 to 0.25   | How far the cursor shrinks toward its tip while pressed |
|              | `glide_min`       | 0 to 1      | The shortest glide, in seconds                          |
|              | `glide_speed`     | 200 to 10000 | Points per second a glide covers beyond `glide_min`    |
|              | `glide_max`       | 0 to 2      | The longest glide, in seconds                           |
|              | `drag_step`       | 0 to 0.5    | Seconds to follow one drag step                         |
|              | `dip_in`          | 0.01 to 0.5 | The dip on press, in seconds                            |
|              | `dip_out`         | 0.01 to 1   | The spring back on release, in seconds                  |
|              | `fade_in`         | 0 to 1      | The fade in on first appearance, in seconds             |
|              | `fade_out`        | 0 to 1      | The fade out when the cursor is cleared, in seconds     |
|              | `outline_hold`    | 0 to 3      | Seconds the outline stays after the last event          |
|              | `outline_fade`    | 0 to 1      | The outline's fade out, in seconds                      |
|              | `idle_rest`       | 0 to 5      | Seconds at rest before the cursor breathes              |
|              | `idle_ease`       | 0.01 to 2   | Seconds the breath takes to ease in                     |

A glide takes `glide_min` plus the distance over `glide_speed`, at most
`glide_max`. A timing of 0 makes that step instant. A new timing applies to
the next event; one already under way keeps its times.

## How it is drawn

`crates/cursor` holds everything that knows no platform: the settings, the
timeline (`Cursor`), the shape's distance field and a wgpu renderer that draws
one shader pass to a transparent surface. The macOS part is in `crates/view`
(`cursor.rs`): a click-through `NSView` with a `CAMetalLayer`, which the shell
places above the page's container as its sibling. Another platform attaches the
same renderer to its own transparent surface.

The glass refracts the page under it. For that the overlay asks WebKit for a
snapshot of a 96-point square around the cursor (larger when `size_px` or the
ring's settings make the glass reach further), at most 15 times a second
while the cursor moves and twice a second while it rests, one at a time. The
snapshot renders web content only, so the cursor is never in it. Where the
page shows straight through the glass the overlay is transparent and the live
page is seen; only the bending at the rim uses the snapshot. Until a snapshot
arrives, and when the cursor outruns it, the glass is drawn from its lighting
alone and the two looks cross-fade.

The overlay draws only when the picture changes: every frame while the cursor
moves, 30 times a second while it only breathes, not at all while it holds
still. With Reduce Motion on, it never glides or breathes. Nothing is drawn while the
window is not visible, and while no cursor is shown the surface is hidden and
its memory released.

## For apps that embed the view

`AppKitHost::agent_cursor_view` returns the overlay; put it above the view the
tabs are mounted in and keep it on that view's frame. Call
`AppKitHost::clear_agent_cursor` when a person takes a tab over
(`Event::TakenOver`): the host connection does not hear of takeovers. An app
that never asks for the view never creates a GPU device.
