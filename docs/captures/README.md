# App captures

These show the Mac app, built from source and running with an empty profile.
They are not evidence for Linux desktop, Windows, or an installed release.

| | |
| --- | --- |
| Date | 2026-12-20 |
| Build | `3c876dfa`, `scripts/mac-app.sh --no-install`, ad-hoc signed |
| Host | macOS 27.3 (26C62), Apple M4 |
| Tab engine | WebKit, in the app's own window |
| Agent | Claude Code 2.1.352 with Claude Sonnet 5.5, over `clast-browser mcp` |
| Page | [`fixtures/app-demo.html`](../../fixtures/app-demo.html) on a loopback server |

| File | Shows |
| --- | --- |
| [`note-ready.png`](note-ready.png) | A private note on the pale button, before sending |
| [`note-answered.png`](note-answered.png) | The same note after the agent edited the page and answered |
| [`note-round-trip.mp4`](note-round-trip.mp4) | Picking, writing, sending, the edit, and the answer |

All three come from one run. A script made the person's clicks and typed the
note. The agent read the note, edited the page's file, reloaded the tab, and
wrote the answer itself. The recording is trimmed at both ends, has no cuts
inside and plays at its original speed. It has no sound, and the desktop
behind the window's rounded corners is black.

## Retake them

Follow the [walkthrough](../guide.md#pin-a-note-and-review-a-fix) with a
separate [state directory](../reference.md#use-it-from-an-agent), so your own
tabs and logins stay out of the picture. The Home page lists the dev servers
on your machine and a join prompt shows the agent's project path, so start
recording after the demo tab is open and the agent has joined.

macOS writes the display's serial number into a screenshot's color profile.
Convert screenshots to sRGB and remove their metadata before you commit them,
then update the table above.
