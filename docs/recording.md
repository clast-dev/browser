# Element recording experiment

Can a sequence of page captures follow a moving element and still show a
pointer when only the pointer moves? Run this probe outside the app with Node
22 and Playwright 1.66.0. It opens fresh headless contexts and loads only
inline test content. Choose `webkit` or `chromium` on macOS and `chromium` or
`firefox` on Linux. A missing engine fails the run.

All four runs passed the pixel, cancellation and target replacement checks.
Open a sample in a browser to play it.

| Host | Animated PNGs |
| --- | --- |
| macOS 27.2.1, arm64 | [WebKit 27.2](recording/webkit.png) · [Chromium 160.0.8195.19](recording/chromium.png) |
| Linux arm64, Playwright v1.66.0 Noble container | [Chromium 160.0.8195.19](recording/linux-chromium.png) · [Firefox 162.0](recording/linux-firefox.png) |

```sh
engine=webkit
out=$(mktemp -d)
npm install --prefix "$out" --ignore-scripts --no-audit --no-fund playwright@1.66.0
"$out/node_modules/.bin/playwright" install "$engine"
NODE_PATH="$out/node_modules" node scripts/recording.js "$engine" "$out/frames"
ffmpeg -loglevel error -framerate 6 -i "$out/frames/%d.png" -plays 0 -f apng "$out/sample.png"
echo "$out/sample.png"
```

Inspect the numbered PNGs or open the optional animated PNG in a browser.
Six frames per second is a playback choice. The probe waits for each frame
to finish before requesting the next one.

The target moves right for six steps, then stays still. A cyan dot follows
trusted pointer events. A detached canvas draws it over each capture using
viewport coordinates minus the target origin. Frames 6 through 11 must have
byte-identical raw PNGs while the dot moves. The click at (200, 80) turns
the circle green. The probe checks the decoded dimensions, two opposite corners,
pointer center and circle color in all 13 frames. A magenta surround and an
unrelated red page in a separate context make a wrong crop easy to see.
No desktop capture API is involved.

Cancellation discards the outstanding read and ends the iterator. A new
iterator stops when the original node is replaced, even if its replacement
looks identical. A screenshot error fails the run. There is no viewport
fallback or background frame queue.

## Engine limits

The probe observes input in the test page. A bare Chromium screenshot missed
the pointer in the first frame. Clast's Mac view already exposes the tab and
viewport point in `AgentCursorState` (see `crates/view/src/cursor.rs`). A
recorder needs to pair that state with the correct tab, frame and scale
without relying on page cooperation. The probe steps the animation between
reads. It cannot establish synchronization during
continuous motion, sustained frame rate or native window occlusion behavior.

The [Mac recorder](reference.md#record-an-element-on-mac) samples a page
rectangle in WebKit and Chromium independently of viewport repaints. It
checks the pinned element before and after each read. A frame can still
include content that covers the element during capture. Use an unrotated
main-frame element. In WebKit, reset page and pinch zoom first. The pointer
observer keeps one page-local position and expires within two seconds of
the last sample. No samples are requested after Stop.

Linux Chromium supports cropped frames through the owner connection.
Linux and Windows desktop controls remain unverified. Firefox on Linux
has no recording loop or page pointer feed in Clast. Its backend uses BiDi
`browsingContext.captureScreenshot` with an element clip and
`input.performActions` in `crates/engine-firefox/src/lib.rs`. Those calls
alone do not supply a synchronized pointer or track the picked node across
frames. Firefox rejects recording requests. Before enabling them, exercise
node replacement, moving crops and human and agent pointer input through
the Linux service. The Playwright sample above tests a separate path.
