# Markdown Preview freeze on Linux Wayland

## [Important] The GTK event loop can block the whole window

At commit `7a33300e3a0`, `native/crates/app/src/webview/linux.rs::pump_gtk` runs GTK on the GPUI main thread. After a complete GLib iteration, `native/crates/app/src/webview/linux/pump.rs::Pump::ran` can call `glib_poll` to plan the next wakeup. That helper calls `g_main_context_prepare` and `g_main_context_query` and returns without a matching check. GDK can leave a Wayland read pending across that return.

When WebKitGTK initializes graphics in `native/crates/app/src/webview/linux.rs::Native::new`, another reader can wait for that pending read on the same thread. The window then stops processing input. [Issue #856](https://github.com/rokartur/rscode/issues/856) includes a matching stack. [Issue #885](https://github.com/rokartur/rscode/issues/885) describes the Markdown Preview trigger. This static review did not capture a local stack or reproduce the freeze. A freeze in the text editor alone needs separate investigation.

## Regression check

Compare [PR #836](https://github.com/rokartur/rscode/pull/836) and [PR #863](https://github.com/rokartur/rscode/pull/863). Require the pump to leave no pending Wayland read before returning control to GPUI. Existing doorbell tests cover wakeups and descriptor replacement without exercising GDK.

On Wayland, start a fresh process, open a small Markdown file as text, then switch to Markdown Preview. Verify the preview renders, typing still works after switching back, and the window closes normally. Repeat with an SVG as the first webview in a fresh process and compare with X11. Check idle wakeups after the change.
