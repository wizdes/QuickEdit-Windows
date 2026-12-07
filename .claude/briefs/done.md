# Done: QuickEdit for Windows tabs copy Chrome 158 on Windows 11

## The request, word for word
"stick to how it is today on Windows; it's actually fine as a UI design. Copy how the tabs work on Chrome though (make it pixel perfect)"
Answers: measure a real Chrome window; no icon in tabs; copy "Width and closing", "Hover card", "Unsaved dot". Not the tab search button.

## What was built (branch build/chrome-tabs, commits c88d2bf and 2ddc705 on 712b6b2)
- crates/qe-shell/src/strip.rs: Chrome's tab geometry (56-256 view width, 18 overlap, slot inset 3, top radius 10, bottom flare 12, 2x16 separators hidden beside the active or hovered tab, title 11 in at Segoe UI 12 fading over its last min(20, w/3), 28-wide X around a 16 circle, inactive X only at slot >= 90, + as a 28 circle). Widths are floored, extra pixels go to the leftmost tabs. Restored row 39 (tab top at screen y 6), maximized 40. Today's colours kept, with Chrome's neutral roles for hover, separator and title.
- Hover card: crates/qe-shell/src/card.rs (size and drawing), window.rs (CardHost, timer, show/move/hide), qe-ui create_passive popup (no focus, no capture), qe-app ui.rs fills the detail line with the file's folder or "Not saved". Chrome's delay: 300 + 500*ln(w-64+1)/ln(193), +500 at w >= 256; immediate if a card closed under 300 ms ago. Hidden on press, drag, inactive window, motion, leaving the row.
- Tests: existing qe-shell tests were updated to Chrome's numbers (the old numbers no longer apply); overflow tests close by middle-click because inactive tabs at minimum width have no X. New tests for the card's wait, target, size, position and saved pictures.

## Please look hard at
- window.rs card lifetime: timers, popup destroy on window close, re-entrancy through sync_anim_timer, the RefCell borrows.
- strip.rs hit testing of the 28-wide X versus the tab and the drag hold.
- Any place a width or a pixel could be off by one at 125%, 150%, 200%.
