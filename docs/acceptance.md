# Note capture acceptance

Run `cargo run -q --manifest-path scripts/check/Cargo.toml -- window page_view`
on a Mac. Set `CLAST_SHELL_CAPTURE_DIR` to an empty directory for window
captures. The native test picks a counter heading, sends a note, removes the
heading, then restores it in a different color. The service tests also run on
Linux with Chromium.

| Journey | Start | Success signal | Test | Browser check | Paths |
| --- | --- | --- | --- | --- | --- |
| Pin a note | Pick the counter heading and send the draft | The original survives a reload and the answer carries its framing | `a_picked_plain_div_survives_a_reload_and_a_round_trip` | Check the original and returned thumbnails in the same card | `crates/engine/`, `crates/engine-chromium/`, `crates/engine-webkit/`, `crates/engine-hosted/`, `crates/view/`, `crates/service/`, `crates/protocol/`, `crates/sdk/` |
| Compare matched images | Open either thumbnail and select Divider | Drag, arrows, Home and End reveal the same region of both images | `viewer_divider_reuses_textures_at_both_extremes` | Resize the window, zoom and pan. The split stays proportional and the heading stays aligned. Escape returns focus to the thumbnail. | `crates/shell/src/macos/`, `crates/shell/tests/native/page_view.rs` |
| Inspect unmatched images | Open an answer that fell back to the viewport, or a pair without geometry | Side by side preserves proportions and the viewer explains why Divider is unavailable | `comparison_requires_matching_capture_metadata`, `legacy_pair_stays_side_by_side_even_with_identical_pixels` | Check Before and After at Fit and Actual size. A missing image leaves the other available. | `crates/shell/src/notes.rs`, `crates/shell/src/macos/viewer.rs`, `crates/engine-firefox/` |

Use the native window size and a resized window. Check a long title, slow
image loading and missing captures. Review visible changes on a Mac before
merging, including changes from dependency updates.

## Address bar and Settings

| Journey | Start | Success signal | Test | Native check | Paths |
| --- | --- | --- | --- | --- | --- |
| Find a setting | Type `frames` in the address bar | The watched-tab frame rate leads and selecting it highlights the row in Settings | `choosing_a_setting_opens_its_section_and_marks_the_row` | Use `-- window address_suggestions` to select the result and search again in Settings | `crates/shell/src/settings_search.rs`, `crates/shell/src/suggest.rs`, `crates/shell/src/macos/address_suggestions.rs`, `crates/shell/src/macos/settings.rs` |
| Pick where the address opens | Type `ch`, `wk:` or `settings:` in the address bar | Tab accepts a prefix chip, and Return opens the chosen engine or setting | `the_prefix_chip_follows_the_address_edit`, `engine_prefixes_open_new_tabs_from_both_address_fields` | Use `-- window address_suggestions` to accept a chip, open a new WebKit tab, and find the list in Settings → Search | `crates/shell/src/address_prefix.rs`, `crates/shell/src/macos.rs`, `crates/shell/src/macos/address_suggestions.rs`, `crates/shell/src/macos/personal.rs` |
| Search with your own engine | Add an engine with the keyword `yt` in Settings → Search, or enable one found on a site | `yt cats` opens that engine's results, and Make default sends plain searches there | `the_form_adds_edits_and_refuses_engines`, `a_keyword_searches_its_engine_in_the_tab_shown`, `a_loaded_page_reports_the_description_it_links_to`, `search_engines::tests` | Use `-- window address_suggestions` to visit a site that describes its search, see it listed as not enabled, and search it by keyword | `crates/shell/src/search_engines.rs`, `crates/shell/src/macos/search_link.rs`, `crates/shell/src/macos/settings/engines.rs`, `crates/engine/src/search_link.js` |
| Choose what starts at login | Open Settings → Service in `Clast Browser.app` | The chosen button stays selected after a logout and login, and only that choice runs | `login::tests` | On a Mac (a VM works), pick each choice, log out and in, and check the processes, the menu bar and Settings | `crates/shell/src/login.rs`, `crates/shell/src/macos/login.rs`, `scripts/mac-app.sh` |
| Resize the browser's own controls | Settings → Appearance, or ⌃⌘+ and ⌃⌘− | Sidebar, tabs, toolbar and Settings are legible and unclipped at 80% and 150%, pages keep their size, and the choice survives a restart | `interface_size_scales_the_chrome_and_survives_a_relaunch`, `interface_size_survives_a_relaunch` | On a Mac, capture the tabs, the address suggestions and every Settings section at 80% and 150%, then restart the app | `crates/shell/src/macos/theme.rs`, `crates/shell/src/macos/sidebar.rs`, `crates/shell/src/macos/settings.rs`, `crates/shell/src/macos/address_suggestions.rs`, `crates/shell/src/macos/sidebar_hint.rs`, `crates/shell/src/macos/annotation.rs` |
| Judge the agent cursor's look | Open Settings → Agent cursor | Four sample pages each repeat an action, and moving a slider shows its effect at once | `cursor_preview::tests` | Use `-- window settings_view` to see the pages play, park a cursor with a click, pause and resume. Check the narrowest window, the largest cursor and Reduce Motion | `crates/shell/src/cursor_preview.rs`, `crates/shell/src/macos/settings/preview.rs`, `crates/shell/assets/cursor-preview/` |

## Linux watched-tab spike

Serve `fixtures/` on loopback. Open `linux-watch.html` in a Chromium workspace
using an agent client. Get the session ID from `clast-browser sessions list`
and keep the tab ID returned by the agent. From a Wayland session, run
`cargo run --locked -p clast-browser-shell --bin linux-watch -- SESSION TAB`.
The window uses the same service and state directory as the agent.

| Journey | Success signal | Paths |
| --- | --- | --- |
| Watch and resize | The frame fits both window sizes. The tab keeps its CSS viewport, and clicking the scaled field and button works at each size. | `crates/shell/src/linux_watch.rs`, `crates/shell/src/watched_input.rs`, `fixtures/linux-watch.html` |
| Take control and hand back | The agent can edit before takeover. After Take control, a fresh agent edit gets `under_human_control`. Type, click Save message and scroll in the window. After Hand back, the same agent sees the saved message and edits the same tab again. | `crates/shell/src/linux_watch.rs`, `fixtures/linux-watch.html` |
| Copy, cut, paste and compose | Under Human control, copy and cut `Grüße` from the message field with Ctrl+C and Ctrl+X and paste it into another app. Copy `Äpfel` there and paste it into the field with Ctrl+V. Try copy followed immediately by paste, and copy with no selection. Type dead acute then e, then use an input method. Preedit shows in the field and each result appears once. Click Hand back mid-composition: the click commits what was composed, as in a browser, and the agent can edit the field. Under Agent control, clipboard shortcuts leave the page and clipboard as they were. | `crates/shell/src/linux_watch.rs`, `crates/shell/src/watched_input.rs`, `fixtures/linux-watch.html` |
| Answer page dialogs | In Page dialogs, acknowledge Alert, accept and dismiss Confirm and Prompt, and choose Leave and Stay. Check the origin and the page's answer for each kind. Double-click to open a confirmation, open one with Enter, and take control with one already open. The buttons dim for 400 ms on each opening or takeover. A key held from that period and a click that starts in it leave the dialog open. At 420 × 260, use Up, Down, Page Up, Page Down and the wheel in a long prompt. The scrollbar shows where you are, and the field and buttons stay visible. Try typing during the delay, then edit a long default with an umlaut, a dead key, an input method and paste. Left, Right, Home and End move the visible caret. Try Enter, Escape and a click on the dimmed page, and confirm page input resumes without a stuck button. Check that a long toolbar notice wraps and that page clicks still land on the intended element. Verify the agent gets `under_human_control` when it tries to answer during Human control. Hand back with a dialog open, then answer and edit the same tab from the agent. | `crates/shell/src/linux_watch.rs`, `crates/shell/src/watched_input.rs`, `crates/sdk/src/lib.rs`, `crates/service/src/lib.rs`, `fixtures/linux-watch.html` |
