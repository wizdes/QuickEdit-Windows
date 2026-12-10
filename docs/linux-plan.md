# QuickEdit for Linux: plan

Read first: this file, then `docs/plan.md`, `docs/design-spec.md`, `docs/STATE.md`, the memory notes `quickedit.md` and `quickedit_windows.md`, and the Mac app in `wizdes/QuickEdit` for the look and behavior (clone it read-only next to this repo). Mac reference shots: `docs/images/window-light.png` and `window-dark.png` in `wizdes/QuickEdit`.

## Goal

Run this app as a real Linux app on `yili-rog-wolf` (Ubuntu 26.04, GNOME on Wayland, x86_64). It looks like the Mac version and shares code with the Windows version. It installs on this box and ships as a `.deb` and a `.tar.gz` on its existing release repo. The user approved the plan on 2026-12-09 ("go ahead"). Plan page: https://claude.ai/artifact/1qj6hExXBrcoDW5bH6TKiM

The same plan runs for QuickEdit (`wizdes/QuickEdit-Windows`), Kelpi (`wizdes/Kelpi`) and Taba (`wizdes/Taba`), one Claude session per repo, all at the same time.

## User decisions (2026-12-09)

1. Mac look, not the Windows look. The Mac app is the reference for look and behavior.
2. Mac window buttons: red, yellow and green circles at the top left. They close, minimize and maximize. Ignore GNOME's button-layout setting.
3. All Mac menus live in one `⋯` button. Every shortcut still works.
4. Release: install on this box (app menu entry, file open from Files), plus a `.deb` and a `.tar.gz` on the app's existing GitHub release repo.
5. Taba uses the stock CEF 158.0.6 Linux build first, with no H.264. An own CEF build comes later.
6. All three apps are built at the same time.
7. Linux code lives in this repo and shares logic with the Windows code. Windows-only code moves behind a platform switch.
8. Tests may open windows on the live desktop. They never send keys or clicks to a window that is not theirs: check the focused window before every key, as the Windows traps in memory say.

## Choices to check (made by root, listed on the plan page)

1. Taba runs through XWayland (X11), not native Wayland, because CEF 158's Wayland embedding is not reliable. It may look soft at fractional scaling.
2. Kelpi and QuickEdit use GTK4 only as the host: window, keys, input methods, clipboard, file dialogs, drag and drop. They draw everything inside the window themselves, as the Windows apps do. GTK4 may add 40 to 80 ms to the first window.
3. Linux work lives on branch `linux`. Shared-code moves change Windows code, so `linux` merges to `main` only after the Windows tests pass on the Windows PC (`alpha-wolf`), run by a session there. On this box, prove that Windows still compiles with `cargo check --target x86_64-pc-windows-msvc` (Rust) after every move. The moves must not change behavior.
4. Apple's fonts can't ship. Inter for the interface, Geist Mono for monospace text. Bundle both (both are under the SIL Open Font License).
5. Cmd becomes Ctrl, as on Windows. Ctrl+Q quits.
6. Input methods (ibus, fcitx) work in the editors, through GTK's input method context.
7. Data folders follow XDG: `~/.local/share/<App>` for documents and notes, `~/.config/<App>` for settings.
8. Not in v1: screen readers, real printing (PDF export instead, as on Windows), Flathub and Snap, H.264 in Taba, ARM builds, KDE testing.

## This box

- No `sudo` (CLAUDE.md). GTK4, Graphene, Vulkan and Enchant dev files are unpacked without root into `~/.local/sysroot`. Before any build that needs them, run `. ~/.local/sysroot/env.sh` (bash) or set the same variables. Root proved a gtk4-rs 0.10 window builds and opens this way on 2026-12-09. To add a dev package: `apt-get download <pkg>`, `dpkg -x <deb> ~/.local/sysroot`, then fix `prefix=` in its `.pc` file and any `.so` link that points at a missing file (see `env.sh`'s comment).
- Already installed: Rust 1.99 (rustup, with the `x86_64-pc-windows-msvc` target and `llvm-rc`), GCC 15, CMake 4.2 (Ninja is not installed: use CMake with Make, or put a release binary of `ninja` in `~/.local/bin`), GTK3 dev, Pango, cairo, xkbcommon, Wayland client, Xvfb, `dpkg-deb`, ImageMagick, Hunspell dictionaries in `/usr/share/hunspell`, Playwright Chromium.
- Hidden-screen tests: `xvfb-run -a` with `GDK_BACKEND=x11`. Real Wayland checks run on the live desktop (`WAYLAND_DISPLAY=wayland-0`), which the user allowed.
- 13 GB of RAM and three sessions build at once: use `cargo -j4` and run one test suite at a time. Run long commands with `agent-config/claude/bin/deadline` and `quiet-run`.
- The Windows PC was not reachable over SSH on 2026-12-09, and this box has no SSH trust to it. Do not add keys or change access there (ask-first).

## Stages and gates (app-studio)

Size: Medium. The look is fixed as "Mac", but Gate 1 still checks how the Mac look lands on Linux.

| Stage | The user can | Gate |
|---|---|---|
| E1 Skeleton | Start the app from the GNOME app menu; the Mac title row with the three circles shows; the one job works roughly | Gate 1: one page with 3 title-row options (circle size, row height, font size), each beside the Mac shot. The user picks. |
| E2 Main job | Do the main job all day, in light and dark | Gate 2: the user uses the app on this box |
| E3 Match Windows | Use every feature on the Windows feature list | none |
| Finish | Every screen in every state, light and dark, at 100% and 200% scale; final review (`router/consult.py done`) | Gate 3: the user uses every screen and reads the known issues; release waits for "ready" |
| Release | Install the `.deb`; download from GitHub | none |

Every milestone publishes a page (orchestrate step 5) and moves on. E1 starts with the platform split, so later builders can work on Linux crates in parallel.

## Rules every builder brief copies

- Fix bugs test-first. Never delete, skip or loosen an existing test.
- A Windows-only file moves behind `#[cfg(windows)]` (Rust) or into a `windows/` platform folder; its logic and tests stay the same. After each move: Linux `cargo test -p <crate>` and Windows `cargo check --target x86_64-pc-windows-msvc -p <crate>` both pass.
- Picture tests draw through the real Linux renderer, never a separate painter.
- No timers or animation at idle; the caret blink stops when the window loses focus.
- Never run the app on the user's real data folder in tests: point it at a temp folder.

## QuickEdit specifics

- **Code:** new crates in `crates/ql-*` (Linux) in this workspace. Every `qe-*` crate pulls in the `windows` crate today, so nothing builds on Linux yet. E1.1 makes the `windows` dependency `[target.'cfg(windows)'.dependencies]` in each crate and moves the files that call it behind `#[cfg(windows)]`. Reuse after the split: `qe-api`, `qe-buffer`, `qe-codec`, `qe-editor`, `qe-docs`, `qe-tools`, `qe-settings`, the logic in `qe-layout`, `qe-views` and `qe-pdf`. Replace on Linux: `qe-render` (Pango), `qe-shell`, `qe-ui`, `qe-app`; `qe-ime` becomes GTK's input method context; `qe-spell` gets an Enchant backend (Hunspell `en_US`); `qe-a11y` is not in v1.
- **Look:** the Mac window (TextEdit style), not the Windows Chrome tabs: three circles at the top left, Mac title, Mac tabs shown only at 2+ tabs, line-number gutter and document map as on Mac 1.2.x. Font: Geist Mono for text, Inter for the interface. All Mac menus in `⋯`.
- **Files:** open from the Files app and the command line; a `.desktop` file claims `text/plain`. Files from Files open as a tab in the last used window, as on Windows. Saves keep the Windows safety rules (write to a temp file, then rename; keep permissions). Very large files: same limits as Mac and Windows (512 MiB read-only).
- **Fails if:** a save is lost or damaged, the first window takes over 100 ms (stretch: under 50 ms), or typing p99 is over 4 ms in a live window.
- **Windows check here:** `cargo check --workspace --target x86_64-pc-windows-msvc` passed on 2956033 (26 s).
- **E1 milestones (draft):** E1.1 the cfg split (one builder per few crates, each with the Windows check); E1.2 Linux window: circles, title, open a file, type, save, through `qe-editor` and `qe-buffer`; E1.3 test kit (Xvfb launch, window screenshot, first-frame and typing timers); Gate 1 page.
- **Release:** `.deb` and `.tar.gz` on `wizdes/QuickEdit` releases (the Mac app's public repo) after Gate 3.
