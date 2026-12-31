use super::*;

impl App {
    /// Destroy every overlay surface (the dummy bottom surface stays alive as the
    /// event-loop anchor so the post-teardown capture tick still fires).
    pub(super) fn destroy_surfaces(&mut self) -> Vec<Task<cosmic::Action<Msg>>> {
        // DRAGON-255 released the capture single-instance lock here — the moment the
        // overlays were PERMANENTLY gone — so a lingering PREVIEW editor couldn't keep
        // blocking the next daemon "Region" / global hotkey (the "nothing happens" bug).
        // DRAGON-351 deleted that lock outright (every launch is now its own instance),
        // so there is nothing left to release and the bug cannot recur by construction.
        //
        // macOS: the AeroSpace pause exists ONLY to protect the capture overlays, so
        // resume the tiling WM the moment they're permanently gone (capture committed
        // -> preview, recording stopped, teardown) instead of at process exit — the
        // preview/settings windows are ordinary windows the WM should manage as
        // usual. Every permanent overlay-close routes through here (toolbar rebuilds
        // and portal re-seeds use their own close paths and keep the pause). The
        // finish_session/exit resumes stay as idempotent backstops (the PAUSED flag
        // clears on the first resume, so later calls no-op).
        #[cfg(target_os = "macos")]
        {
            crate::platform::mac::window::resume_tiling_wm();
            self.aerospace_guard = None;
        }
        // DRAGON-437 (Windows): the overlays are going away, so the finalize driver has
        // nothing left to drive. Without this the tick keeps hunting for destroyed HWNDs and
        // eventually reports a give-up for overlays nobody is waiting on.
        #[cfg(windows)]
        self.stop_overlay_finalize();
        // Windows (DRAGON-281): the countdown/recording overlays may have been made
        // click-through (`recreate_active_overlays` set `passthrough_active`); this is a
        // PERMANENT overlay close (capture committed → preview, recording stopped → preview,
        // teardown), so the overlays are gone for good and there is nothing left to hover-
        // poll. Clear the flag here so `sub_passthrough`'s 60ms tick stops instead of running
        // forever under the (heavy) preview — the same class of stray-tick-under-preview
        // pegging `sub_meter_tick` guards against (DRAGON-247). The normal restore-to-region
        // path (`restore_interactive_overlays`) already clears it; this covers the commit/
        // teardown paths that never route through there. Windows-gated so mac stays
        // byte-identical (its passthrough poll idles harmlessly on the empty output list).
        #[cfg(windows)]
        {
            self.passthrough_active = false;
            self.passthrough_solid = None;
        }
        // DRAGON-612: a HELD accept refers to the picker overlay that is about to be gone, so
        // drop it HERE rather than letting the next poll tick notice. Two reasons, and the
        // second is the one that matters. It stops `sub_accept_pending` keeping a 16ms tick
        // alive for a request nothing can answer, which on the commit path means the whole
        // preview phase. And it means a stale `Instant` can never outlive the overlay it was
        // measured against, which is the shape a late fire would have. The gate's `on_overlay`
        // term would decline on the very next tick regardless (`outputs` is emptied just
        // below), so this is the same answer given one update sooner, with no timer armed to
        // give it.
        self.accept_pending = None;
        // DRAGON-691: the live ink surface goes with them. It is not in `self.outputs` (its
        // own surface, so the recording keeps the ink while the toolbar's overlay is excluded
        // from it), so it would otherwise survive its own session and sit over the preview.
        // The SCENE is dropped too: this is a permanent overlay close, so there is nothing
        // for the strokes to be drawn on ever again.
        let mut cmds: Vec<_> = vec![self.close_ink_surface()];
        self.ink.tool = crate::ink::InkTool::Pointer;
        self.ink.live = None;
        // The LOG is kept, not cleared, and that is the DRAGON-691 amendment 2 change: a
        // window recording's ink is composited in AFTER the session, so the strokes have to
        // outlive the surface they were drawn on. `stop_recording` hands the log to the bake;
        // `finish_session` drops it with the process.
        self.ink.window_rects.clear();
        self.ink.window_rect_misses = 0;
        cmds.extend(self.outputs.iter().map(|o| self.close_overlay_surface(o.id)));
        self.outputs.clear();
        // `lab/flatpak`: the fallback window's close was just issued (through the helper
        // above); clearing the id FIRST-thing-after means its `Closed` echo reads as our
        // own teardown, never as an out-of-band loss.
        #[cfg(target_os = "linux")]
        {
            self.fallback_window = None;
        }
        cmds
    }

    /// Close ONE capture-overlay surface by id, whatever backs it. On the normal Linux
    /// path that is a layer-surface destroy, exactly as before. On the `lab/flatpak`
    /// fallback path only the granted output's entry is backed by a real surface (the
    /// fullscreen toplevel, closed via `window::close`); every other `OutputState` holds
    /// a placeholder id that never got a surface, so there is nothing to destroy and a
    /// layer-surface destroy would be addressed to a surface that never existed.
    #[cfg(target_os = "linux")]
    fn close_overlay_surface(&self, id: window::Id) -> Task<cosmic::Action<Msg>> {
        if self.fallback_window == Some(id) {
            return window::close(id);
        }
        if self.overlay_fallback_active() {
            return Task::none();
        }
        super::shell::close_surface(id)
    }

    /// macOS/Windows: every overlay is a plain window; the shell close is already right.
    #[cfg(not(target_os = "linux"))]
    fn close_overlay_surface(&self, id: window::Id) -> Task<cosmic::Action<Msg>> {
        super::shell::close_surface(id)
    }

    /// The one-shot session is finished — capture shared, preview closed, or an
    /// unrecoverable error — so end the process. This is THE lifecycle seam for the
    /// one-shot app model: every "we're done" path routes through here.
    ///
    /// macOS residency now lives in a SEPARATE menu-bar daemon (`crate::daemon`,
    /// DRAGON-130) that spawns each capture as a one-shot child, so a capture process
    /// ALWAYS exits at finish — even with `resident` on in config — exactly like
    /// Linux. (Before, this branched to an in-app idle; that idle was retired when the
    /// daemon took over.) The macOS pre-exit teardown (resume the tiling WM + release
    /// the AeroSpace babysitter) still runs so the WM is restored before we go.
    pub(super) fn finish_session(&mut self) -> Task<cosmic::Action<Msg>> {
        // DRAGON-419: the VERDICT line. This is the one seam every ending routes through, so
        // it is the one place that can guarantee a reader is never left inferring an outcome
        // from the absence of lines. It names the last `diag::note_failure` this process
        // recorded — or `delivered` when there was none — plus whether the capture reached
        // disk, which is the single split that halves the search space on a "nothing
        // happened" report. Costs nothing when the log is off.
        crate::diag::session_end("finish_session");
        // DRAGON-659: a countdown's early-spawned recording worker that nothing promoted is
        // still capturing. THIS is the lifecycle seam every ending routes through, so one
        // call here covers the endings the two explicit cancel paths do not: a teardown, a
        // tray "Cancel countdown", `fail_session`. Idempotent, and a no-op on every session
        // that never armed a video countdown.
        self.abandon_warming();
        // DRAGON-694: the live-annotation media guard ends with the session, so other players
        // resume even if a tool was still armed at an ending `clear_recording_state` never
        // reached (a teardown, a `fail_session`). Explicit, though the process exiting would
        // close the babysitter's stdin and resume them anyway; that last net is what makes a
        // crash safe, and this one is what makes the ordinary path immediate.
        self.ink_duck = None;
        // DRAGON-174: the per-session status icon lives for the WHOLE session and exits
        // with it — tear it down here (removes an own NSStatusItem / ksni item; reverts a
        // resident relay to idle). Explicit even though the process exits right after, so
        // an own item never lingers a frame and the resident sees the clean disconnect.
        self.drop_session_icon();
        // DRAGON-322: drop this instance's cross-process state markers before we exit so a
        // recording/preview marker never lingers past the process (a stale marker is also
        // swept by `any_other_recording`'s liveness check, this is the tidy path). Idempotent.
        crate::instance::set_recording_marker(false);
        crate::instance::set_preview_marker(false);
        // DRAGON-582: and the colour picker's window marker, on the same terms.
        crate::instance::set_color_picker_marker(false);
        // DRAGON-336 phase 3b: stop hosting handoffs, marker FIRST then listener, so no
        // sibling can discover us at any point during teardown. Dropping the host unlinks
        // its socket (or stops the Windows pipe thread, DRAGON-651); any handoff still
        // sitting unacked in its channel drops with it, which closes that connection
        // WITHOUT an `ok` — precisely the signal that sends the waiting sibling back to
        // doing the job itself (nothing is ever consumed without a positive ack, see
        // `crate::preview_ipc`). Explicit rather than left to process exit, so the
        // listener is gone before the last surface is.
        //
        // Both markers above are cleared BEFORE this, which is what makes the "just closed"
        // and "mid-close" cases collapse into the one fall-back rule: whichever of the two
        // a sibling catches us in, it never gets an ack, so it opens its own window.
        // DRAGON-613 rides this unchanged; the picker window's listener is the same field.
        #[cfg(any(unix, windows))]
        {
            self.handoff_host = None;
        }
        #[cfg(target_os = "macos")]
        {
            // A session that made itself the active app (its editor) hands the keyboard
            // back to the app the capture started from; every other session does nothing.
            // Requested here, before the exit is queued, so it is on its way when the
            // process goes. See `platform/mac/wm/return_focus.rs`.
            crate::platform::mac::return_focus::on_session_end();
            crate::platform::mac::window::resume_tiling_wm();
            // Release the AeroSpace death-pipe babysitter (DRAGON-130): dropping the
            // guard closes the child's stdin → it fires `aerospace enable on` on EOF —
            // a harmless double of the resume above (idempotent by design).
            self.aerospace_guard = None;
        }
        // Windows (DRAGON-246): GUARANTEE the process actually dies. `cosmic::iced::exit()`
        // only queues an `Action::Exit` the winit runtime must still process to unwind the
        // event loop; if a settings child's window was destroyed out-of-band (see
        // `sub_settings_liveness`) or the runtime otherwise fails to tear down, the process
        // would linger as a ZOMBIE holding the settings named mutex + pid file — and then
        // every later daemon "Settings" click finds the lock held and self-exits, so nothing
        // appears. A short-delay hard-exit thread is the backstop: on the normal path
        // `iced::exit()` unwinds and `main` returns (terminating this detached thread
        // mid-sleep) WELL before the grace elapses, so `process::exit` never runs and there
        // is no added latency; only a wedged runtime reaches it, converting a forever-zombie
        // into a clean ~1.5s exit. Every `finish_session` caller has already completed its
        // file/clipboard/notify work (finalize/bake results are awaited before this seam), so
        // the delayed exit can cut nothing off. Linux/macOS never arm this — their
        // `iced::exit()` reliably terminates — keeping their behavior byte-identical.
        //
        // DRAGON-436 — THE INVARIANT THIS WATCHDOG DOES *NOT* COVER, read before adding any
        // wait to a failure path: this thread is armed HERE, which is to say only once
        // `finish_session` has been REACHED. Anything that can stop a session from reaching
        // it is outside this budget entirely. The Windows failure alert is exactly such a
        // thing (a modal with nobody at the screen to dismiss it), which is why
        // `platform::windows::alert::show` arms its OWN absolute process budget before the
        // box goes up, and why `fail_session` bounds its dismissal wait. Neither of those is
        // redundant with this 1.5s grace: they cover the span BEFORE it exists. If you add
        // another user-blocking step ahead of `finish_session`, it needs the same treatment.
        #[cfg(windows)]
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            log::warn!(
                "DRAGON-246: iced::exit() did not terminate the process within the grace \
                 window — forcing process exit (the settings mutex/pid would otherwise leak)"
            );
            std::process::exit(0);
        });
        cosmic::iced::exit()
    }

    pub(super) fn teardown(&mut self) -> Task<cosmic::Action<Msg>> {
        // DRAGON-419: an explicit Escape / ✕ is an ORDINARY ending, and saying so is what
        // stops a reader treating it as the failure they came looking for. Recorded only when
        // nothing has already gone wrong — a cancel AFTER a real failure must not overwrite
        // the diagnosis with "the user quit".
        if crate::diag::last_failure().is_none() {
            crate::diag::note_failure(
                crate::diag::Failure::Cancelled,
                "the user closed the session (Escape / the toolbar close button)",
            );
        }
        let mut cmds = self.destroy_surfaces();
        cmds.push(self.finish_session());
        Task::batch(cmds)
    }

    /// An EXPLICIT quit (the toolbar ✕ / `WindowChromeMsg::Quit`): tear the overlays
    /// down and exit. Identical to `teardown()` — `finish_session` already resumes the
    /// tiling WM and releases the AeroSpace babysitter on macOS before exiting, so no
    /// separate quit path is needed now that residency lives in the daemon.
    pub(super) fn quit_now(&mut self) -> Task<cosmic::Action<Msg>> {
        self.teardown()
    }

    /// Build a per-output `Layer::Overlay` surface. `input_zone`: None = full
    /// input, Some(rects) = only those rects are interactive (rest click-through).
    /// `keyboard` enables ON-DEMAND keyboard input (focus on click); `false` = none.
    /// Over a fullscreen application it is none either way: a click that takes focus
    /// minimizes a fullscreen game (see `capture_flow::overlay_keyboard`).
    #[cfg(target_os = "linux")]
    pub(super) fn overlay_surface(
        &self,
        output: OutputHandle,
        id: window::Id,
        input_zone: Option<Vec<cosmic::iced::Rectangle>>,
        keyboard: bool,
    ) -> Task<cosmic::Action<Msg>> {
        let keyboard = keyboard && !self.fullscreen_in_front();
        super::shell::overlay_surface(output, id, input_zone, keyboard)
    }

    // macOS/Windows: there is no per-output `overlay_surface` method — the capture
    // overlays are minted directly through `shell::overlay_window` (which MINTS the
    // window id, unlike the layer-shell path that takes a pre-chosen one) by
    // `seed_outputs_mac` below, and countdown/recording keep the windows in place
    // (the recreate/restore methods are no-ops off Wayland).

    /// macOS/Windows: seed `self.outputs` + mint one capture overlay window per
    /// display, once at startup. This replaces the Wayland `OutputEvent` → `on_output`
    /// path (there is no output-event subscription off Wayland). Mirrors `on_output`'s
    /// guards: `settings` gets no overlays, and `editor <file>` opens the file's
    /// preview on the active output instead of any capture overlay.
    #[cfg(not(target_os = "linux"))]
    // The final overlay-seeding branch is a cfg'd macOS `{ return … }` block followed by
    // a cfg'd-out `not(macos)` tail; dropping `return` there is a compile error, so allow
    // the lint on macOS only (Linux compiles the tail branch and never sees it).
    #[cfg_attr(target_os = "macos", allow(clippy::needless_return))]
    pub(super) fn seed_outputs_mac(&mut self) -> Task<cosmic::Action<Msg>> {
        // `settings` is a standalone window with no capture overlays.
        if self.settings.only {
            return Task::none();
        }
        // DRAGON-680: so is `color --viewer`, the colour picker's result window with no
        // overlay phase behind it. Its own window is opened from `init` (through
        // `WindowChromeMsg::OpenPaletteViewer`), so there is nothing to do here but refuse.
        if self.palette_viewer {
            return Task::none();
        }
        // DRAGON-431: a macOS too old to capture. `App::init` already suppressed the scene
        // grab and the tiling-WM pause, so nothing has touched ScreenCaptureKit — this is
        // where the session ENDS, because it is the first point that has both a `&mut self`
        // and a `Task` to route through `fail_session` (which records the failure, shows the
        // DRAGON-415 alert, and exits cleanly).
        //
        // Checked after the `settings` guard and before everything else on purpose: a
        // settings launch is perfectly usable on 13 and must not be interrupted, while every
        // branch below this leads to a capture one way or another.
        #[cfg(target_os = "macos")]
        if !crate::platform::mac::capture_supported() {
            let (major, minor) = crate::platform::mac::os_version();
            let forced = if crate::platform::mac::force_unsupported_os() {
                " [FORCED by CCK_TEST_FORCE_UNSUPPORTED_OS]"
            } else {
                ""
            };
            log::error!(
                "capture needs macOS 13 or later; this is {major}.{minor}{forced} \
                 (DRAGON-431/DRAGON-444). Ending the session with a message instead of aborting \
                 inside ScreenCaptureKit."
            );
            crate::diag::note_failure(
                crate::diag::Failure::UnsupportedOs,
                "capture launch on a macOS older than 13.0, whose ScreenCaptureKit lacks the \
                 selectors every capture path needs",
            );
            return self.fail_session();
        }
        // The permission-checker window (`permissions` / missing-grant routing) is
        // likewise a standalone window — no capture overlays, and no tiling-WM pause
        // (nothing is being captured). Same guard shape as settings.
        if self.permissions.window.is_some() {
            return Task::none();
        }
        // `editor <file>`: no capture overlays — open the preview on the active
        // output, mirroring `on_output`'s preview branch.
        if self.preview_mode {
            // DRAGON-427: the spawned editor child opens the handed-over capture through the
            // SAME mapping the unix socket host uses, so the two transports can never drift
            // into opening slightly different documents.
            if let Some(req) = self.startup_handoff.take() {
                return self.open_handoff_preview(&req).unwrap_or_else(Task::none);
            }
            if let Some((path, is_video)) = self.startup_preview.take() {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                return self.open_external_preview(path, size, is_video);
            }
            return Task::none();
        }
        // DRAGON-295: an IMMEDIATE picker-free capture (`--active-window` / `--active-monitor`,
        // typically from a daemon global hotkey). Resolve the target NOW (mac/Windows read a real
        // global cursor position) and drive it straight through the capture pipeline, minting NO
        // overlay windows. On a failure to resolve (no frontmost window, no display under the
        // cursor) we fall through to the normal overlay so the user can still pick. This
        // immediate-in-`seed_outputs_mac` path is macOS/Windows ONLY: Linux ALSO sets `immediate`,
        // but resolves it via the `on_output` → deferred `RunImmediate` flow (it needs the full
        // output list + the `pointer_output()` cursor probe first), not here.
        #[cfg(not(target_os = "linux"))]
        if let Some(imm) = self.startup_immediate.take() {
            if let Some(task) = self.immediate_capture(imm) {
                return task;
            }
            log::warn!(
                "immediate capture ({imm:?}) could not resolve a target; \
                 falling back to the picker overlay"
            );
        }
        // Tiling-WM handling (DRAGON-154): by default AeroSpace never manages the
        // overlays at all (the pre-order-front chrome strip opts them out of its
        // detection), so there is nothing to pause. The legacy whole-session pause
        // survives behind CCK_AEROSPACE_PAUSE=1; when engaged it is slow (1–3s), so
        // it runs off the UI thread and the overlays are minted from the follow-up
        // `SeedOverlays` message once it's done.
        #[cfg(target_os = "macos")]
        {
            // A pause (if opted into) was already KICKED at `App::init` entry
            // (`early_pause_tiling_wm`), so it has been running in parallel with the
            // whole scene grab. Here we only WAIT for it to finish before minting
            // overlays — usually already done (and instant in the default no-pause
            // mode), so this returns near-instantly instead of paying 1-3s serially.
            crate::util::timing_mark("seed_outputs_mac: awaiting early tiling-WM pause (spawn_blocking)");
            return Task::perform(
                async {
                    crate::util::timing_mark("seed_outputs_mac: early-pause wait started");
                    let _ = tokio::task::spawn_blocking(
                        crate::platform::mac::window::wait_for_early_pause,
                    )
                    .await;
                    crate::util::timing_mark("seed_outputs_mac: early-pause wait done");
                },
                |()| cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::SeedOverlays)),
            );
        }
        // No tiling-WM integration off macOS yet — seed immediately.
        #[cfg(not(target_os = "macos"))]
        self.seed_overlays_mac()
    }

    /// macOS/Windows: mint one capture overlay window per display. Split out of
    /// `seed_outputs_mac` so a slow tiling-WM pause (the CCK_AEROSPACE_PAUSE escape
    /// hatch; a no-op in the default no-pause mode) can fully complete first — when
    /// engaged, the overlays are created into an already-paused WM (no burst).
    #[cfg(not(target_os = "linux"))]
    pub(super) fn seed_overlays_mac(&mut self) -> Task<cosmic::Action<Msg>> {
        crate::util::timing_mark("seed_overlays_mac: minting overlay windows (begin)");
        // macOS (DRAGON-130): this runs AFTER the off-thread tiling-WM pause completed
        // (`seed_outputs_mac` awaits it before emitting `SeedOverlays`). Arm the
        // death-pipe babysitter now so a crash / force-quit mid-session still
        // re-enables AeroSpace (the child restores on pipe EOF). `engage` no-ops
        // (returns None) unless WE actually paused a tiling WM.
        #[cfg(target_os = "macos")]
        {
            self.aerospace_guard = crate::platform::mac::window::AerospaceGuard::engage();
        }
        let mut cmds = Vec::new();
        // Focus the overlay on the display UNDER THE POINTER so Escape / shortcuts
        // work without a click first, right where the user is working; fall back to
        // the primary display (origin 0,0) when the pointer maps to no display. A
        // borderless winit window can become key on mac.
        let mut focus_id: Option<window::Id> = None;
        let mut primary_id: Option<window::Id> = None;
        #[cfg(target_os = "macos")]
        let pointer = Some(crate::platform::mac::global_pointer_position());
        #[cfg(not(target_os = "macos"))]
        let pointer: Option<(i32, i32)> = None;
        // DRAGON-436 QA hook (Windows only). The zero-display path below is invisible by
        // construction and needs a genuinely broken machine to reach, so there is no way to
        // check by hand that it now speaks. Setting `CCK_TEST_FORCE_NO_OUTPUTS=1` makes the
        // enumeration answer EMPTY and drives that path on a working machine. A review aid
        // in the same spirit as `CCK_STARTUP_BUDGET_SECS` (see `startup_guard`), not a
        // supported setting: it is read once, here, and nothing else consults it.
        #[cfg(windows)]
        let descs = {
            const FORCE_NO_OUTPUTS_ENV: &str = "CCK_TEST_FORCE_NO_OUTPUTS";
            // How long to wait before asking the system a second time (below).
            const RETRY_AFTER: std::time::Duration = std::time::Duration::from_millis(100);
            if std::env::var_os(FORCE_NO_OUTPUTS_ENV).is_some_and(|v| v == "1") {
                log::warn!("{FORCE_NO_OUTPUTS_ENV}=1: pretending the system returned no displays");
                Vec::new()
            } else {
                let first = crate::screenshot::output_descs();
                if first.is_empty() {
                    // DRAGON-436: ask ONCE more before believing it. `EnumDisplayMonitors`
                    // can legitimately answer empty for a moment during a display-mode
                    // change, a dock/undock, or a monitor waking — and the hotkey that
                    // starts a capture is exactly the kind of thing a user presses right
                    // then. Without this, a transient blip becomes a modal telling somebody
                    // with working monitors to restart their computer. One retry, 100ms,
                    // paid only on a path that is already about to fail: imperceptible when
                    // it is a blip, and it costs a broken machine nothing that matters.
                    log::warn!(
                        "no displays on the first enumeration — re-checking once in {}ms \
                         before treating it as a failure",
                        RETRY_AFTER.as_millis()
                    );
                    std::thread::sleep(RETRY_AFTER);
                    crate::screenshot::output_descs()
                } else {
                    first
                }
            }
        };
        #[cfg(not(windows))]
        let descs = crate::screenshot::output_descs();
        // DRAGON-437 QA hook (Windows only): `CCK_TEST_BREAK_OVERLAY_TITLE=1` skips the
        // overlay titling below, so `find_by_title` can never match and `place_overlay` can
        // never succeed. That is the only way to exercise the finalize driver's give-up path
        // (10s deadline → `Failure::OverlayNeverShown` → the visible alert) on a healthy
        // machine. A review aid in the same spirit as `CCK_STARTUP_BUDGET_SECS`, not a
        // supported setting. Read ONCE, here, outside the per-display loop.
        #[cfg(windows)]
        let skip_title = std::env::var_os("CCK_TEST_BREAK_OVERLAY_TITLE").is_some_and(|v| v == "1");
        #[cfg(not(windows))]
        let skip_title = false;
        if skip_title {
            log::warn!(
                "CCK_TEST_BREAK_OVERLAY_TITLE=1: overlays will not be titled, so their native \
                 placement can never match"
            );
        }
        for desc in descs {
            if self.outputs.iter().any(|o| o.name == desc.name) {
                continue;
            }
            let logical_size = (
                desc.logical_size.0.max(0) as u32,
                desc.logical_size.1.max(0) as u32,
            );
            let (id, open) = super::shell::overlay_window(desc.logical_pos, logical_size);
            if desc.logical_pos == (0, 0) {
                primary_id = Some(id);
            }
            if let Some((px, py)) = pointer {
                let (ox, oy) = desc.logical_pos;
                let (w, h) = (logical_size.0 as i32, logical_size.1 as i32);
                if px >= ox && px < ox + w && py >= oy && py < oy + h {
                    focus_id = Some(id);
                }
            }
            cmds.push(open);
            // Title the window with the display name (hidden in the UI, but AppKit
            // keeps it) so `place_overlay` can match this exact NSWindow to its
            // display when the `OverlayOpened` handler configures it natively.
            // (`skip_title`, read once above, is the DRAGON-437 QA hook.)
            if !skip_title {
                cmds.push(self.set_window_title(desc.name.clone(), id));
            }
            // DRAGON-448: this display's CAPTURE-units-per-POINT, resolved per output (a
            // mixed-DPI desktop gives each overlay its own). Windows reads the monitor's
            // own `dpi / 96`; macOS answers 1.0, so its overlays are byte-identical.
            let point_scale = crate::platform::overlay_point_scale(&desc.name);
            self.outputs.push(OutputState {
                output: desc.name.clone(),
                id,
                name: desc.name,
                logical_pos: desc.logical_pos,
                logical_size,
                point_scale,
                #[cfg(not(target_os = "linux"))]
                placed: std::cell::Cell::new(false),
                #[cfg(target_os = "macos")]
                frame_pending: std::cell::Cell::new(false),
            });
        }
        // DRAGON-437 (Windows): arm the finalize re-driver the moment overlays exist. Armed
        // on EVERY mint (a re-seed re-arms it), cleared by the tick once every output is
        // confirmed placed, by a give-up, and by any overlay teardown. The DEADLINE is not
        // stamped here — the first delivered tick does that; see `overlay_finalize_deadline`.
        // macOS does not need any of this: its `place_overlay` is single-phase, its open
        // follow-up is delivered, and a give-up there still draws the overlay.
        #[cfg(windows)]
        if self.outputs.iter().any(|o| !o.placed.get()) {
            self.overlay_finalize_pending = true;
            self.overlay_finalize_deadline = None;
        }
        if self.outputs.is_empty() {
            // DRAGON-436: the macOS line is unchanged. Windows gets its own, because there is
            // no Screen Recording grant there to deny, and sending a Windows user to a
            // privacy pane that does not exist is the exact mistake the alert's honesty rule
            // is written against (see `app::failure`).
            #[cfg(target_os = "macos")]
            log::warn!(
                "no displays returned for the capture overlay — Screen Recording \
                 permission may be denied (grant it in System Settings and restart)."
            );
            #[cfg(windows)]
            log::warn!(
                "no displays returned for the capture overlay — the system reported no \
                 monitors, so this session can mint no window."
            );
            // DRAGON-419: this is the DRAGON-413 shape and it is the worst one in the app —
            // zero overlays are minted, but `no_main_window(true) + exit_on_close(false)` means
            // the process does NOT exit. It becomes an invisible, immortal child.
            crate::diag::note_failure(
                crate::diag::Failure::NoOutputs,
                "zero displays for the capture overlay — this process mints no window",
            );
            // DRAGON-415 (macOS) and DRAGON-436 (Windows): and now it DOES exit, having said
            // why. This was the worst silent failure in the app: the user presses the
            // shortcut, sees nothing at all, and is left with an invisible child per press.
            //
            // Both platforms take the SAME exit for the same reason — a session that mints
            // no window can deliver nothing, and must not linger. What differs is only what
            // `fail_session` can say about the cause. On macOS this is also the exact shape a
            // Screen Recording grant that is not usable takes, because ScreenCaptureKit
            // answers an ungranted enumeration with an EMPTY list rather than an error, so
            // the preflight there says which of the two it is. Windows has no such grant, so
            // it reports the plain "no displays came back" message and nothing more.
            //
            // Linux never compiles this function at all (see the cfg on it), so its
            // warn-and-continue is untouched.
            return self.fail_session();
        }
        if let Some(id) = focus_id
            .or(primary_id)
            .or_else(|| self.outputs.first().map(|o| o.id))
        {
            // macOS (DRAGON-186 Phase 5b): grab the previously-active window's pixels
            // NOW, while its owning app is still frontmost, BEFORE `gain_focus` fires.
            // `gain_focus` USED to activate our accessory process, which deactivated that
            // app and re-rendered its window in the INACTIVE appearance (grayed traffic
            // lights, dimmed title bar). That activation was never meant to happen (a
            // capture child is never activated, DRAGON-150/151) and it is what minimized
            // fullscreen games, so `platform/mac/wm/activation.rs` now drops it and
            // `gain_focus` only makes the overlay KEY. The grab below stays: the overlay
            // taking key can still change the previous window's chrome, and under the
            // `CCK_MAC_CAPTURE_ACTIVATES=1` escape hatch the old activation is back.
            // All our window-pixel grabs otherwise happen
            // AT/AFTER this activation, so they capture the gray look. This synchronous
            // pre-activation grab is the one deterministic point where the active
            // window's LIVE active pixels can still be read; window-mode commit prefers
            // them. Only the frontmost window changes appearance on activation (macOS
            // renders every other window inactive already), so a single grab suffices.
            // DRAGON-204/212: this pre-activation colored grab is consumed ONLY by a
            // DELAYED window capture. A NON-delayed pick re-focuses and re-grabs the picked
            // window FRESH at commit (DRAGON-194's `capture_window_active`, the same reason
            // DRAGON-196 dropped the daemon pre-grab), so the launch grab is redundant there
            // and only cost ~SCK-serialized latency on the critical path — it blocks
            // seed_overlays AND starves the Cocoa event loop that sets the title / places the
            // overlay, which was the bulk of the ~2s window-launch time. A delayed capture
            // (`capture_live`) instead grabs the LIVE post-delay screen and never re-focuses,
            // so for it these pre-activation pixels are the only colored source. Run it ONLY
            // for a delayed window launch; region / monitor / scan never consume it, and a
            // lazy switch INTO window mode can't reinstate a colored grab anyway (our overlay
            // is already frontmost). (Window kind is never Scanner, so the delay test alone
            // captures `capture_live` here.)
            #[cfg(target_os = "macos")]
            if self.mode == Mode::Window && self.configured_delay_secs() > 0 {
                self.grab_active_window_pixels();
            }
            // Windows: not over a composited fullscreen application. This is winit's `focus_window`,
            // which takes the foreground, and that minimizes a fullscreen game
            // (`platform::win_foreground`).
            #[cfg(windows)]
            let take_focus = !crate::platform::windows::foreground::keeps_foreground();
            #[cfg(not(windows))]
            let take_focus = true;
            if take_focus {
                cmds.push(window::gain_focus(id));
            }
        }
        // Arm the button meters for the overlay we just seeded: on a `record` launch the
        // kind is set at init WITHOUT going through `SetKind`, so `sync_meters` never ran
        // and both channels' armed-idle meters sat idle. This is the macOS overlay-up seam
        // — the parity point for the Linux output-hotplug meter arming. Idempotent (a
        // no-op if nothing changed).
        self.sync_meters();
        crate::util::timing_mark("seed_overlays_mac: overlay open tasks batched (done)");
        Task::batch(cmds)
    }

    /// macOS (DRAGON-186 Phase 5b, fixed DRAGON-189): synchronously capture the pixels
    /// of the window(s) that carry the ACTIVE (colored-traffic-light) appearance RIGHT
    /// NOW, before our overlay's `gain_focus` activation deactivates the owning app
    /// (which re-renders its front window in the gray inactive appearance). Deposits into
    /// `self.active_win_px` keyed by toplevel id; the window-mode commit path prefers
    /// these active pixels over any post-activation grab, independent of the freeze
    /// setting.
    ///
    /// DRAGON-189: the target is the FRONTMOST APP's front window
    /// (`NSWorkspace.frontmostApplication`), NOT SCK's per-window `isActive` flag. That
    /// flag can point at a window the OS is *not* coloring (e.g. a background app's
    /// window while Finder — which often has no standard window — is truly frontmost),
    /// so the old grab cached the wrong window and the window the user actually captured
    /// missed the cache and fell through to a gray post-activation grab. We also keep
    /// the SCK-`active` window as a secondary grab (cheap, keyed by its own id) so a
    /// capture of it is covered too. Only the FRONT window of the front app changes
    /// appearance on our activation, so grabbing it colored is the load-bearing fix.
    #[cfg(target_os = "macos")]
    pub(super) fn grab_active_window_pixels(&mut self) {
        crate::util::timing_mark("grab_active_window_pixels: pre-activation active-window grab (begin)");
        // DRAGON-189: prefer the DAEMON's pre-activation grab if it handed us one. The
        // resident daemon grabs the frontmost window's COLORED pixels at hotkey/menu time,
        // BEFORE spawning this child, while the target is still frontmost; by the time this
        // child boots and reaches here the target has lost frontmost (a self-grab now would
        // be GRAY). The handoff arrives via CCK_ACTIVE_WIN_PNG / CCK_ACTIVE_WIN_ID (keyed by
        // the exact windowID, so a user with several windows of one app gets the right one).
        // Absent for a direct `--window` CLI launch (no daemon) — that path falls through to
        // the live grab below, which for a CLI launch is still pre-`gain_focus` and colored.
        if let Some((id, img)) = crate::platform::mac::active_window::load_from_env() {
            let score = crate::platform::mac::traffic_light_colorfulness(&img, 160, 60);
            log::debug!(
                "DRAGON-189 grab_active_window_pixels: seeded from daemon handoff id={id} \
                 traffic_light_colorfulness={score} ({})",
                if score > 60 { "COLORED" } else if score < 10 { "GRAY" } else { "ambiguous" }
            );
            self.active_win_px.insert(id, img);
            crate::util::timing_mark("grab_active_window_pixels: seeded from daemon handoff (colored)");
            // Still run the live grab below as a supplement: it covers the SCK-`active`
            // window too, and is a no-op net cost if it returns the same/other windows.
        }
        // Collect the candidate windows to grab, de-duped by id: the frontmost app's
        // FRONT window (the one the OS colors and the user is looking at), plus SCK's
        // `active` window as a secondary. Only these two matter for the colored-vs-gray
        // fix, so we don't grab the front app's whole window list (keeps the synchronous
        // pre-mint grab cheap — every extra SCK grab is ~40-70ms on the critical path).
        let mut targets: Vec<crate::platform::compositor::Toplevel> = Vec::new();
        if let Some(pid) = crate::platform::mac::frontmost_app_pid()
            && let Some(front_win) = crate::platform::mac::list_windows_owned_by(pid).into_iter().next()
        {
            targets.push(front_win);
        }
        for t in crate::platform::mac::list_windows() {
            if t.active && !targets.iter().any(|x| x.id == t.id) {
                targets.push(t);
            }
        }
        if targets.is_empty() {
            crate::util::timing_mark("grab_active_window_pixels: no front-app / active window (skip)");
            return;
        }
        let front = {
            let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
            ws.frontmostApplication().and_then(|a| a.localizedName().map(|n| n.to_string()))
        };
        let mut grabbed = 0;
        for t in &targets {
            // Never clobber a colored daemon handoff for this id with a (now-gray) live
            // re-grab: the daemon's pre-activation pixels are authoritative (DRAGON-189).
            if self.active_win_px.contains_key(&t.id) {
                continue;
            }
            if let Some(img) = crate::platform::mac::capture_window(&t.id) {
                // DRAGON-189 empirical probe (debug-gated): the grabbed window's
                // traffic-light colorfulness, so `RUST_LOG=debug` on a real launch shows
                // these pixels are COLORED (>60) at grab time, not GRAY (<10, the bug).
                let score = crate::platform::mac::traffic_light_colorfulness(&img, 160, 60);
                log::debug!(
                    "DRAGON-189 grab_active_window_pixels: front_app={front:?} window={:?} \
                     traffic_light_colorfulness={score} ({})",
                    t.title,
                    if score > 60 { "COLORED" } else if score < 10 { "GRAY (bug)" } else { "ambiguous" }
                );
                self.active_win_px.insert(t.id.clone(), img);
                grabbed += 1;
            }
        }
        if grabbed > 0 {
            crate::util::timing_mark("grab_active_window_pixels: active-window pixels grabbed (colored, pre-activation)");
        } else {
            crate::util::timing_mark("grab_active_window_pixels: capture_window returned None (fallback to live)");
        }
        // Debug dump hook (DRAGON-189 before/after proof only): with CCK_DUMP_ACTIVE_PX=<dir>
        // set, write every active_win_px entry to <dir>/active-<id>.png and log its
        // traffic-light score, so a real WINDOW-flow run can be eyeballed. Never set in
        // production; a no-op otherwise.
        if let Some(dir) = std::env::var_os("CCK_DUMP_ACTIVE_PX") {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            for (id, img) in &self.active_win_px {
                let score = crate::platform::mac::traffic_light_colorfulness(img, 160, 60);
                let p = dir.join(format!("active-{id}.png"));
                let _ = img.save(&p);
                log::debug!(
                    "DRAGON-189 dump active_win_px id={id} score={score} ({}) -> {}",
                    if score > 60 { "COLORED" } else if score < 10 { "GRAY" } else { "ambiguous" },
                    p.display()
                );
            }
        }
    }

    /// macOS/Windows: apply the native NSWindow tweaks to a capture overlay once it has
    /// opened (view installed). On macOS this hides the titlebar chrome, raises it above
    /// the menu bar, and sets the exact full-display frame (the tiling WM is globally
    /// paused for the session, so the overlay stays put — no per-frame fighting needed).
    /// Retries briefly if the window's async-set title hasn't landed yet. Ignores ids
    /// that aren't ours.
    ///
    /// macOS also owns the DRAGON-204 paint gate here, and since DRAGON-646 it opens that gate
    /// on iced's viewport rather than on the NSWindow's frame. The two are not the same
    /// moment: this function moves the WINDOW synchronously and iced learns about it from a
    /// `Resized` event that has not been delivered yet, so content drawn in between is laid
    /// out for the pre-clamp size and stretched to fit the post-clamp window. The body says
    /// what that cost, measured.
    #[cfg(not(target_os = "linux"))]
    // The macOS retry branch is a cfg'd `{ return … }` block followed by a cfg'd-out
    // `not(macos)` tail; dropping `return` there is a compile error, so allow the lint on
    // macOS only.
    #[cfg_attr(target_os = "macos", allow(clippy::needless_return))]
    pub(super) fn configure_overlay(&self, id: window::Id, attempt: u8) -> Task<cosmic::Action<Msg>> {
        let Some(o) = self.outputs.iter().find(|o| o.id == id) else {
            return Task::none();
        };
        #[cfg(target_os = "macos")]
        {
            // How long to keep polling for the NSWindow title to land (set by an async
            // change-title task, so it can lag the open-task completion): 30 × 40ms ≈
            // 1.2s, far longer than the one-or-two frames it normally takes.
            const MAX_ATTEMPTS: u8 = 30;
            const RETRY_MS: u64 = 40;
            /// How long the DRAGON-646 paint gate waits for iced's viewport to catch up with
            /// the frame `place_overlay` just set, before drawing anyway.
            ///
            /// A BOUND, not a delay: the resize normally lands within a frame or two, and the
            /// `ConfigWindowResized` arm releases the gate the moment it does. This is only
            /// what stops a resize that never arrives from leaving the overlay invisible,
            /// which would be a far worse bug than the stretched frame it is preventing. 150ms
            /// because the whole point of the gate is to be released by the event, so this
            /// wants to be comfortably longer than the event takes rather than tight.
            const OVERLAY_FRAME_SETTLE_MS: u64 = 150;
            use crate::platform::mac::window::Placement;
            let placement =
                crate::platform::mac::window::place_overlay(&o.name, o.logical_pos, o.logical_size);
            if placement != Placement::Unmatched {
                // Opt the overlay out of the user's tiling WM via the portable seam. The
                // pre-order-front chrome strip already classified it as an AeroSpace popup;
                // this backstops that title-scoped, through the shared entry point.
                crate::platform::opt_out_of_tiling(&o.name);
                // DRAGON-690: and out of the recordings WE make. This overlay draws the
                // recording chip for the whole session, so without this the controls are in
                // every display / region video. Done HERE, at placement, rather than at
                // recording start: the macOS content filter is built on the worker thread
                // the moment a recording begins, so registering any later is a race, and
                // registering early costs nothing (the id only ever feeds our own filter).
                crate::platform::exclude_window_from_capture(&o.name);
                // A tiling WM never manages the overlay (the DRAGON-154 chrome-strip opt-out,
                // or the escape-hatch pause), so nothing re-homes it — no burst needed.
                //
                // DRAGON-204 marked `placed` HERE, so the view stops rendering transparent and
                // draws the UI "now that the window sits at its final full-display frame".
                // DRAGON-646: the WINDOW does, but iced's viewport for it does not yet, and
                // the view is laid out against the viewport. The overlay is minted at winit's
                // `AlwaysOnTop` level, below the menu bar, so AppKit clamps it at creation
                // (measured: 2048x1330 asked for, 2048x1286 given) and the `setFrame` inside
                // `place_overlay` grows it back. winit only learns that from a `Resized` event
                // it has not delivered yet, so a content frame drawn now is laid out for 1286
                // points and displayed in a 1330-point window: everything is stretched 3.4%
                // vertically until the event lands, and then it snaps. Measured on a
                // `--region` launch: the corrected size reached iced 169ms after this line, so
                // the selection box sat several pixels low for a sixth of a second and then
                // jumped up. That jump is DRAGON-646, and it is intermittent for the obvious
                // reason: it only shows if a frame is actually presented inside the gap.
                //
                // So `placed` waits for the viewport, not for the window. `Unchanged` means no
                // resize was issued and none is coming, so there is nothing to wait for and
                // this is byte-identical to the old path.
                if placement == Placement::Unchanged {
                    o.placed.set(true);
                    crate::util::timing_mark("configure_overlay: place_overlay MATCHED (overlay visible + framed) *** USER SEES UI ***");
                    return Task::none();
                }
                // `Reframed`: hold the paint gate until `ConfigWindowResized` reports this
                // window at the size we just gave it. Holding it is also CHEAP, and that is
                // not a coincidence: the empty `Space` the gate draws is what keeps the main
                // thread free enough to process the resize promptly, where the expensive first
                // content frame would block it (measured at 53-148ms) and let the stale size
                // sit on screen for the whole of it.
                o.frame_pending.set(true);
                crate::util::timing_mark(
                    "configure_overlay: place_overlay MATCHED (reframed; waiting for the surface)",
                );
                let id = o.id;
                return Task::perform(
                    async move {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            OVERLAY_FRAME_SETTLE_MS,
                        ))
                        .await;
                    },
                    move |()| {
                        cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::OverlayFrameSettled(
                            id,
                        )))
                    },
                );
            }
            crate::util::timing_mark("configure_overlay: place_overlay not matched yet (title lag, will retry)");
            if attempt >= MAX_ATTEMPTS {
                log::warn!(
                    "overlay for '{}' never matched its NSWindow after {MAX_ATTEMPTS} attempts \
                     — it may be mispositioned",
                    o.name
                );
                // DRAGON-204: give up gating — draw the overlay even if it never matched,
                // so a window we couldn't place isn't left permanently invisible.
                o.placed.set(true);
                return Task::none();
            }
            // Title not applied yet — re-emit to try again shortly (place_overlay is
            // idempotent; a stable unique key means this converges once it lands).
            return Task::perform(
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(RETRY_MS)).await;
                },
                move |()| {
                    cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::OverlayOpened(
                        id,
                        attempt + 1,
                    )))
                },
            );
        }
        // DRAGON-229 stage 7: Windows places the overlay natively via SetWindowPos
        // (winit treats Position::Specific as LOGICAL and over-scales physical coords on
        // HiDPI), matching THIS process's overlay window by the title = display name.
        // Retries briefly if the async-set title hasn't landed yet (like the mac path).
        #[cfg(target_os = "windows")]
        {
            const MAX_ATTEMPTS: u8 = 30;
            const RETRY_MS: u64 = 40;
            if self.try_place_overlay_once(o) {
                return Task::none();
            }
            if attempt >= MAX_ATTEMPTS {
                // DRAGON-437: NOT a give-up any more. This chain is only the FIRST of two
                // drivers; `sub_overlay_finalize` keeps re-driving from a timer (which, unlike
                // this one-shot follow-up chain, is delivered to a backgrounded process) and
                // owns the real deadline. Ending the chain here used to strand the window
                // CLOAKED and off-screen forever: a title that only matches near the end of
                // the budget leaves `place_overlay` in phase 1, and phase 2 needs a LATER call
                // that never came.
                log::warn!(
                    "overlay for '{}' not placed after {MAX_ATTEMPTS} chain attempts — chain \
                     budget exhausted; the finalize subscription keeps driving",
                    o.name
                );
                // Parity with the pre-DRAGON-437 shape, which applied this on BOTH the placed
                // and the exhausted branch. Cheap and idempotent, and if the finalize driver
                // does land this window later the countdown/recording overlay must not be
                // interactive — better applied twice than dropped once.
                self.apply_overlay_click_through(&o.name);
                return Task::none();
            }
            Task::perform(
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(RETRY_MS)).await;
                },
                move |()| {
                    cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::OverlayOpened(
                        id,
                        attempt + 1,
                    )))
                },
            )
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            let _ = (o, attempt);
            Task::none()
        }
    }

    /// Windows (DRAGON-437): ONE attempt to place `o`'s overlay, recording the placement and
    /// running the post-placement steps if it lands. Returns whether it is now placed.
    ///
    /// The single source both drivers share. `configure_overlay`'s follow-up chain wraps it
    /// in a 40ms retry loop; `sub_overlay_finalize`'s tick calls it exactly once per tick and
    /// starts no loop of its own. That asymmetry is deliberate: re-entering the whole chain
    /// per tick would leave ~15 overlapping chains alive at once (a 1.2s chain started every
    /// 80ms), each calling `place_overlay` — which enumerates every top-level window — on the
    /// UI thread, for the full 10s deadline, in exactly the already-broken case this driver
    /// exists for. One attempt per tick is all the two-phase dance ever needed: phase 2 just
    /// wants A call after the grace, not a fast one.
    ///
    /// `placed` is set here and NOWHERE else on Windows — in particular never on a give-up,
    /// unlike macOS, where the flag also gates drawing and a give-up must still draw.
    #[cfg(windows)]
    pub(super) fn try_place_overlay_once(&self, o: &OutputState) -> bool {
        let placed = crate::platform::windows::window::place_overlay(
            &o.name,
            o.logical_pos,
            o.logical_size,
            // DRAGON-298: a transient capture SELECTOR must show NO taskbar button (clears
            // the winit-set WS_EX_APPWINDOW that overrides its WS_EX_TOOLWINDOW).
            false,
            // The selector needs keyboard focus for Escape / shortcuts. Over a composited
            // fullscreen application it must do without, because taking focus minimizes a
            // game; its keys then come from `platform::windows::picker_keys`. Over an
            // exclusive one it does take focus, since it would be invisible otherwise.
            crate::platform::windows::foreground::surface_activation(
                crate::platform::win_foreground::OverlayActivation::Activate,
            ),
        );
        if placed {
            // DRAGON-653: mark the FLIP only. `place_overlay` is idempotent and both
            // drivers re-call this on stragglers, so an unguarded mark would repeat.
            // This is the Windows launch timeline's reveal instant: phase 2 landed and
            // the window is uncloaked on its monitor, which is what the dim fade's
            // latch (`dim_now_revealed`) holds for. Without it, "reveal" vs "ramp
            // begins" cannot be read off a timing run. The macOS twins are
            // `configure_overlay`'s "*** USER SEES UI ***" marks.
            if !o.placed.get() {
                crate::util::timing_mark(
                    "place_overlay: phase 2 landed, overlay uncloaked *** USER SEES UI ***",
                );
            }
            o.placed.set(true);
            self.on_overlay_placed(&o.name);
        }
        placed
    }

    /// Windows (DRAGON-437): everything that must happen ONCE a capture overlay is confirmed
    /// on screen. The single source for those steps, because TWO drivers now reach them —
    /// the `OverlayOpened` follow-up chain and `sub_overlay_finalize`'s tick — and a step
    /// that ran on only one of them would be a bug that appears solely in whichever case is
    /// harder to reproduce.
    ///
    /// Every step is idempotent, so it does not matter which driver gets there first or how
    /// often a straggler repeats it.
    #[cfg(windows)]
    fn on_overlay_placed(&self, name: &str) {
        // Opt the overlay out of the user's tiling WM via the portable seam. `place_overlay`
        // already set the komorebi bit pre-show; this is the idempotent, title-scoped
        // confirmation through the shared entry point.
        crate::platform::opt_out_of_tiling(name);
        // DRAGON-690: and out of screen captures, so the recording chip this overlay draws
        // is not in the video. `WDA_EXCLUDEFROMCAPTURE` needs a placed top-level window, so
        // it belongs here with the other once-it-is-on-screen steps rather than in
        // `place_overlay`'s pre-show styling. A build older than 19041 gets no exclusion at
        // all (never `WDA_MONITOR`, whose black box would be worse); the arm decides.
        crate::platform::exclude_window_from_capture(name);
        // DRAGON-280: now the overlay is on-screen (phase 2 done), re-assert HWND_TOPMOST
        // once. place_overlay's two-phase off-screen->on-screen show can race a fullscreen
        // app's own topmost / DWM independent-flip state; a cheap z-order-only SetWindowPos
        // after the present grace pins us above it. No-op if the window is already gone.
        crate::platform::windows::window::reassert_topmost(name);
        self.apply_overlay_click_through(name);
    }

    /// Windows (DRAGON-276): during a COUNTDOWN or RECORDING the overlay must be
    /// click-through so the user can use the screen being captured (the SELECTION overlay
    /// stays interactive — you drag a region). The overlay is recreated per phase, so this
    /// only ever tags the countdown/recording overlays, never the selection one.
    ///
    /// Its own method (DRAGON-437) because both the placed path and the chain-exhausted path
    /// need it, which is exactly what the pre-437 code did before the two were split.
    #[cfg(windows)]
    fn apply_overlay_click_through(&self, name: &str) {
        if self.countdown.is_some() || self.recording.is_some() {
            crate::platform::windows::window::set_click_through(name, true);
        }
    }

    /// Windows (DRAGON-437): the finalize driver has run out of time. Stop trying, and leave
    /// no overlay stranded.
    ///
    /// Returns how many outputs were EVER confirmed placed, which is what decides whether the
    /// session can continue (see `overlay_giveup_action`).
    ///
    /// The abandon step is not optional politeness: a window left mid-dance is DWM-CLOAKED,
    /// and a cloaked window is excluded from composition entirely — invisible on every
    /// display AND absent from screen captures — while the process stays alive holding it.
    /// `abandon_placement` uncloaks and HIDES it, which returns it to the ordinary hidden
    /// state it was minted in.
    #[cfg(windows)]
    pub(super) fn abandon_unplaced_overlays(&mut self) -> usize {
        let mut placed = 0usize;
        for o in &self.outputs {
            if o.placed.get() {
                placed += 1;
                continue;
            }
            log::warn!(
                "DRAGON-437: giving up on the overlay for '{}' — abandoning its placement so \
                 it cannot stay cloaked",
                o.name
            );
            crate::platform::windows::window::abandon_placement(&o.name);
        }
        // The driver is done either way: nothing may keep ticking after a give-up.
        self.stop_overlay_finalize();
        placed
    }

    /// Windows (DRAGON-437): stop the overlay finalize driver.
    ///
    /// One place, because a clock that outlives its outputs is its own bug: the tick would
    /// keep enumerating every top-level window looking for HWNDs that no longer exist, and
    /// then report a give-up for overlays nobody was waiting on. Called on completion, on
    /// give-up, and from every overlay teardown path.
    #[cfg(windows)]
    pub(super) fn stop_overlay_finalize(&mut self) {
        self.overlay_finalize_pending = false;
        self.overlay_finalize_deadline = None;
    }

    /// macOS (DRAGON-130 crash-dodge): strip the native titlebar buttons from the
    /// windowed preview once it has opened (view installed), so a window we had to open
    /// `decorations: true` (to keep `Titled | Resizable` in the mask and dodge the
    /// borderless `is_zoomed` crash — see `shell::preview_window`) still reads as a clean
    /// CSD window. Matches the NSWindow by its title; retries briefly if the async-set
    /// title hasn't landed yet, then gives up. Only acts on the current preview window.
    #[cfg(target_os = "macos")]
    pub(super) fn finalize_preview_window(&mut self, id: window::Id, attempt: u8) -> Task<cosmic::Action<Msg>> {
        // Only our current windowed preview qualifies.
        if self.preview_for(id).is_none() {
            return Task::none();
        }
        const MAX_ATTEMPTS: u8 = 30;
        const RETRY_MS: u64 = 40;
        // The windowed preview is only ever minted AFTER the grab (a window pick covers the
        // grab with the fullscreen overlay, then swaps to this window, DRAGON-219), so it
        // always takes focus for real here — there is no order-front-only pre-open phase.
        // DRAGON-309: resolve the TRIGGER monitor's rect from `preview_output` (the same
        // by-output-name lookup as the overlay preview) and hand it in so the NSWindow is
        // repositioned CENTERED on that monitor — winit's default cascade lands it on the
        // active display, which for a cross-display capture is the wrong one. `editor`
        // (no capture anchor) passes `None` and keeps winit's placement.
        let monitor = self
            .preview_output
            .as_ref()
            .map(|(n, _)| crate::platform::mac::overlay_preview_rect(Some(n.as_str())));
        let matched = crate::platform::mac::window::finalize_preview_window(
            super::shell::PREVIEW_WINDOW_TITLE,
            monitor,
            self.preview_open_size,
        );
        if matched {
            crate::util::timing_mark(
                "finalize_preview_window: matched + placed *** USER SEES THE EDITOR ***",
            );
            // Window vibrancy (DRAGON-268): the windowed preview (a CSD toplevel) is the mac
            // analog of Linux's frosted window / Windows' Mica — reveal the winit-inserted
            // vibrancy by clearing its Metal layer. NEVER the fullscreen OVERLAY preview
            // (that path never reaches here). Gated on the SAME frosted-windows signal
            // (`self.glass`, `Some` unless `CCK_NO_GLASS`) AND that this is actually a windowed
            // preview, exactly like the Windows `frosted_windowed` gate. The chrome already
            // paints translucent from `self.glass`.
            let frosted_windowed = self.glass.is_some_and(|g| g.frosted_windows)
                && self.preview_for(id).is_some_and(|p| p.surface.is_window());
            if frosted_windowed {
                crate::platform::mac::window::enable_window_vibrancy(
                    super::shell::PREVIEW_WINDOW_TITLE,
                );
            }
            // DRAGON-219: a match means this swapped-in window is now placed + focused, so the
            // fullscreen overlay cover that covered the grab (kept until now so the window
            // mapped under it with no flash) has served its purpose — close it. On macOS this
            // is the reliable "window is up" signal (the window's first `Resized` can fire
            // before native placement). No-op for a non-swap open (no cover pending).
            if let Some(overlay) = self.grab_overlay_closing.take() {
                return super::shell::close_surface(overlay);
            }
            return Task::none();
        }
        if attempt >= MAX_ATTEMPTS {
            log::warn!(
                "preview window never matched its NSWindow after {MAX_ATTEMPTS} attempts \
                 — the titlebar buttons may still show"
            );
            return Task::none();
        }
        Task::perform(
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(RETRY_MS)).await;
            },
            move |()| {
                cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::PreviewOpened(
                    id,
                    attempt + 1,
                )))
            },
        )
    }

    /// Windows (DRAGON-233 fix 6): the windowed preview was opened `visible:false`; once its
    /// async-set title lands, CENTER it on its target monitor's work area and show it — the
    /// Windows sibling of the mac finalize above. DRAGON-302: no komorebi opt-out, so a tiling
    /// WM tiles it like a normal window (the tiler then owns placement). Matched by
    /// [`super::shell::PREVIEW_WINDOW_TITLE`]. winit opens a new toplevel at the OS
    /// default cascade (not centered — the user's off-center report), so
    /// [`crate::platform::windows::window::show_centered`] positions it natively while
    /// still hidden (no flash), keeping the restyle-before-show opt-out ordering intact.
    /// The anchor is the capture output when known (`preview_output`), else the display
    /// under the pointer (`editor`). Retries briefly if the title hasn't landed yet
    /// (same 30 x 40ms budget as `configure_overlay`), then gives up loudly. Only acts
    /// on the current preview window. No `WS_EX_TOOLWINDOW`: it keeps its taskbar button.
    #[cfg(target_os = "windows")]
    pub(super) fn finalize_preview_window(&mut self, id: window::Id, attempt: u8) -> Task<cosmic::Action<Msg>> {
        // Only our current windowed preview qualifies.
        if self.preview_for(id).is_none() {
            return Task::none();
        }
        const MAX_ATTEMPTS: u8 = 30;
        const RETRY_MS: u64 = 40;
        let name = self.preview_output.as_ref().map(|(n, _)| n.clone());
        let (pos, size) = crate::platform::windows::window::preview_overlay_rect(name.as_deref());
        let monitor = (pos.0, pos.1, size.0 as i32, size.1 as i32);
        // Mica applies only to the WINDOWED preview (a CSD toplevel) — never the fullscreen
        // OVERLAY preview, exactly like Linux excludes its layer-shell overlay from frosting.
        // Gated on the SAME frosted-windows signal Linux uses (`self.glass`, Some only on
        // Win11 22H2+ and not `CCK_NO_GLASS`-disabled), so the unified toggle turns it off too.
        let frosted_windowed = self.glass.is_some_and(|g| g.frosted_windows)
            && self.preview_for(id).is_some_and(|p| p.surface.is_window());
        let shown =
            crate::platform::windows::window::show_centered(super::shell::PREVIEW_WINDOW_TITLE, monitor);
        if shown {
            crate::util::timing_mark(
                "finalize_preview_window: shown + centred *** USER SEES THE EDITOR ***",
            );
            // DRAGON-281: the native show is confirmed — record it so `sub_preview_finalize`
            // stops re-driving this finalize (it was the safety net for the one-shot open
            // follow-up not being delivered while cck was a background process).
            self.preview_shown_confirmed = Some(id);
            // Native DWM caption buttons (DRAGON-284): the windowed preview is a CSD toplevel
            // like settings, so install the native min/max/close over its owned header.
            // Idempotent (once per HWND); safe under this arm's retry / DRAGON-281 re-drive.
            // Unconditional (not gated on Mica) — the buttons are chrome, not glass.
            crate::platform::windows::caption::install_native_caption_buttons(
                super::shell::PREVIEW_WINDOW_TITLE,
            );
            if frosted_windowed {
                // Frosted-windows material (DRAGON-267 Mica on Win11 22H2+; DRAGON-405 blur-behind
                // on Win10): the windowed preview is now shown — apply it. The chrome already
                // paints translucent from `self.glass`, at the alpha that material calls for.
                crate::platform::windows::window::apply_window_glass(
                    super::shell::PREVIEW_WINDOW_TITLE,
                );
            }
            // DRAGON-305: a WINDOWED single-window capture pre-opened the fullscreen BLOCKER cover
            // to hide the grab/compose, then swapped it for THIS window (`swap_neutral_spinner_to_window`,
            // which set `grab_overlay_closing`). The window mapped UNDER the cover (still painting
            // `grab_cover_view`) with no desktop flash; now it is shown + placed, so the cover has
            // served its purpose — close it. The mac sibling closes it here too (surfaces.rs); no-op
            // for a normal (non-swap) preview open, where nothing is pending.
            if let Some(cover) = self.grab_overlay_closing.take() {
                return super::shell::close_surface(cover);
            }
        }
        if shown || attempt >= MAX_ATTEMPTS {
            if attempt >= MAX_ATTEMPTS {
                log::warn!(
                    "preview window never matched its title after {MAX_ATTEMPTS} attempts \
                     — komorebi may tile it and it may stay hidden"
                );
            }
            Task::none()
        } else {
            Task::perform(
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(RETRY_MS)).await;
                },
                move |()| {
                    cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::PreviewOpened(
                        id,
                        attempt + 1,
                    )))
                },
            )
        }
    }

    /// Windows (DRAGON-233 fix 5): natively place the fullscreen OVERLAY preview once it
    /// has opened — the sibling of mac's `finalize_preview_overlay` below. Reuses the
    /// capture overlay's [`crate::platform::windows::window::place_overlay`]: OR-in
    /// `WS_EX_DLGMODALFRAME` before the first show (komorebi opt-out, race-free), set the
    /// exact physical full-display rect topmost, and activate it so the preview hotkeys
    /// (Save / Copy / Escape) work immediately. Matched by the async-set
    /// [`super::shell::PREVIEW_OVERLAY_TITLE`], so it polls briefly like the others, then
    /// gives up loudly. Only acts on the current preview window.
    #[cfg(target_os = "windows")]
    pub(super) fn finalize_preview_overlay(
        &mut self,
        id: window::Id,
        pos: (i32, i32),
        size: (u32, u32),
        attempt: u8,
    ) -> Task<cosmic::Action<Msg>> {
        if self.preview_for(id).is_none() {
            return Task::none();
        }
        const MAX_ATTEMPTS: u8 = 30;
        const RETRY_MS: u64 = 40;
        let placed = crate::platform::windows::window::place_overlay(
            super::shell::PREVIEW_OVERLAY_TITLE,
            pos,
            size,
            // DRAGON-298: the preview editor KEEPS its taskbar button (leave WS_EX_APPWINDOW set).
            true,
            // DRAGON-305: a normal overlay preview activates for its hotkeys; the pre-open BLOCKER
            // cover (`win_preview_preopen`) shows NON-ACTIVATING so it can't steal the target's
            // foreground during the concurrent grab. It is swapped for the real window afterward.
            //
            // The editor itself activates even when the capture was taken over a fullscreen
            // application: the capture is done, and the editor is a window to work in. The
            // cover is still part of the capture, so there a click may not activate it. It
            // never becomes the editor itself, so nothing has to undo that.
            if self.win_preview_preopen {
                crate::platform::windows::foreground::surface_activation(
                    crate::platform::win_foreground::OverlayActivation::ShowInactive,
                )
            } else {
                crate::platform::win_foreground::OverlayActivation::Activate
            },
        );
        if placed {
            crate::util::timing_mark(
                "finalize_preview_overlay: placed + shown *** USER SEES THE EDITOR ***",
            );
            // DRAGON-281: the overlay is placed + shown — record it so `sub_preview_finalize`
            // stops re-driving this finalize (the safety net for the one-shot open follow-up
            // not being delivered while cck was a background process).
            self.preview_shown_confirmed = Some(id);
            // DRAGON-469: and take the FOREGROUND if another process holds it — the same tail
            // `finalize_preview_window` has run since DRAGON-281, which this arm never got.
            // The re-mint after the Save As chooser is exactly that case: the chooser was our
            // only window, so when it closes the foreground is somebody else's and
            // `place_overlay`'s activating show is refused. Without this the editor comes back
            // topmost but deaf to its own hotkeys.
            //
            // `win_preview_preopen` rides along and is the DOMINANT term (the decision is
            // `platform::overlay_preview_should_refocus`, pure + tested on Linux): it is the
            // SAME flag that made `place_overlay` show non-activating three lines above, and
            // for the same DRAGON-305 reason. That surface is the blocker cover over a
            // single-window grab running off-thread, and raising it would flip the target to
            // its inactive chrome (DRAGON-278) and can fail `foreground_and_verify`, silently
            // skipping the DRAGON-308 glass grab. Inert for a normal capture → preview open,
            // where cck already holds the foreground.
            crate::platform::windows::window::refocus_overlay_preview(
                super::shell::PREVIEW_OVERLAY_TITLE,
                self.win_preview_preopen,
            );
        }
        if placed || attempt >= MAX_ATTEMPTS {
            if attempt >= MAX_ATTEMPTS {
                log::warn!(
                    "overlay preview never matched its window after {MAX_ATTEMPTS} attempts \
                     — it may be mispositioned"
                );
            }
            Task::none()
        } else {
            Task::perform(
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(RETRY_MS)).await;
                },
                move |()| {
                    cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::PreviewOverlayOpened(
                        id,
                        pos,
                        size,
                        attempt + 1,
                    )))
                },
            )
        }
    }

    /// macOS: natively place the fullscreen OVERLAY preview once it has opened (view
    /// installed): raise it to the shielding level, cover the display's full logical
    /// rect (menu bar included), erase the crash-dodge titlebar — the exact
    /// [`crate::platform::mac::window::place_overlay`] recipe the capture overlays
    /// use, matched by the distinct [`super::shell::PREVIEW_OVERLAY_TITLE`]. Then take
    /// keyboard focus so the preview hotkeys (Save / Copy / Escape) work immediately —
    /// the PlainWindows stand-in for the Linux overlay's exclusive keyboard grab (a
    /// borderless window can become key on mac). Matches the NSWindow by its
    /// async-set title, so it polls briefly like `finalize_preview_window`. Only acts
    /// on the current preview window.
    #[cfg(target_os = "macos")]
    pub(super) fn finalize_preview_overlay(
        &self,
        id: window::Id,
        pos: (i32, i32),
        size: (u32, u32),
        attempt: u8,
    ) -> Task<cosmic::Action<Msg>> {
        if self.preview_for(id).is_none() {
            return Task::none();
        }
        const MAX_ATTEMPTS: u8 = 30;
        const RETRY_MS: u64 = 40;
        // DRAGON-646 gave `place_overlay` a three-way answer so the CAPTURE overlay can tell a
        // reframe from a no-op. The preview overlay asks the older question, "did you find
        // it", because it has no `placed` paint gate to hold: it opens over a still image it
        // owns, not over a live desktop it must not photograph, so a frame at the pre-clamp
        // size costs a stretch on a picture that is about to be replaced rather than a capture
        // drawn at the wrong coordinates.
        if crate::platform::mac::window::place_overlay(
            super::shell::PREVIEW_OVERLAY_TITLE,
            pos,
            size,
        ) != crate::platform::mac::window::Placement::Unmatched
        {
            // DRAGON-216: while pre-opening to cover the grab, `place_overlay` has placed +
            // order-fronted it (non-key) — but DON'T take focus yet, which would flip the
            // picked window off frontmost mid-grab. `WindowGrabbed` clears the flag and
            // re-takes focus for real. A normal (deferred) open takes focus immediately.
            return if self.mac_preview_preopen {
                Task::none()
            } else {
                // The overlay editor is above the normal window level, so the capture
                // activation gate cannot recognise it as a real window on its own. The
                // capture is over: open the gate so this `gain_focus` activates us.
                crate::platform::mac::activation::permit();
                // A cold activation can be refused, so it is verified and retried.
                crate::platform::mac::activation::ensure_active_soon();
                window::gain_focus(id)
            };
        }
        if attempt >= MAX_ATTEMPTS {
            log::warn!(
                "overlay preview never matched its NSWindow after {MAX_ATTEMPTS} attempts \
                 — it may be mispositioned"
            );
            return Task::none();
        }
        Task::perform(
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(RETRY_MS)).await;
            },
            move |()| {
                cosmic::Action::App(Msg::WindowChrome(WindowChromeMsg::PreviewOverlayOpened(
                    id,
                    pos,
                    size,
                    attempt + 1,
                )))
            },
        )
    }

    /// A fullscreen `Layer::Overlay` surface for the post-capture preview, on the
    /// capture's monitor. Exclusive keyboard so its hotkeys (Save / Copy / Cancel) work
    /// immediately without a click first; full input so the action buttons are clickable.
    #[cfg(target_os = "linux")]
    pub(super) fn preview_surface(
        &self,
        output: OutputHandle,
        id: window::Id,
    ) -> Task<cosmic::Action<Msg>> {
        self.preview_surface_on(IcedOutput::Output(output), id)
    }

    /// Like [`Self::preview_surface`] but on the compositor's *active* output (the one the
    /// user is on) — used by `editor`, which has no capture selection to anchor to. The
    /// real monitor size arrives later via the surface's resize event.
    #[cfg(target_os = "linux")]
    pub(super) fn preview_surface_active(&self, id: window::Id) -> Task<cosmic::Action<Msg>> {
        self.preview_surface_on(IcedOutput::Active, id)
    }

    #[cfg(target_os = "linux")]
    fn preview_surface_on(&self, output: IcedOutput, id: window::Id) -> Task<cosmic::Action<Msg>> {
        // DRAGON-216: a window pick pre-opens its spinner FOCUS-NEUTRAL so it can't steal
        // the picked toplevel's focus during the grab; `WindowGrabbed` promotes it.
        if self.window_spinner_neutral {
            super::shell::preview_surface_neutral(output, id)
        } else {
            super::shell::preview_surface(output, id)
        }
    }

    /// Exotic platforms (not Linux / macOS / Windows): no fullscreen overlay preview
    /// implementation, so these inert stubs keep the seam total for the
    /// compiled-but-unreachable overlay branch (`preview_surface_for` forces the WINDOW
    /// there via the cfg! fallback). macOS and Windows both grew a real overlay preview
    /// (`finalize_preview_overlay`), so they no longer route through here — hence the
    /// `not(windows)` narrowing (DRAGON-233 fix 5) that keeps them dead-code-free.
    #[cfg(all(not(target_os = "linux"), not(target_os = "macos"), not(target_os = "windows")))]
    pub(super) fn preview_surface(
        &self,
        output: OutputHandle,
        id: window::Id,
    ) -> Task<cosmic::Action<Msg>> {
        let _ = (output, id);
        Task::none()
    }

    #[cfg(all(not(target_os = "linux"), not(target_os = "macos"), not(target_os = "windows")))]
    pub(super) fn preview_surface_active(&self, id: window::Id) -> Task<cosmic::Action<Msg>> {
        let _ = id;
        Task::none()
    }

    /// Recreate every overlay surface click-through except the toolbar's rect (the
    /// active chip — countdown timer or recording stop); everything else is
    /// click-through so the screen can be used/rearranged. Keyboard stays on
    /// (OnDemand) so Escape still works. Shared by the countdown and recording.
    /// `toolbar_layout` reflects the now-active state, so it returns the chip rect.
    #[cfg(target_os = "linux")]
    pub(super) fn recreate_active_overlays(&mut self) -> Task<cosmic::Action<Msg>> {
        // `lab/flatpak`: a plain toplevel has no input zones, so the click-through
        // recreate below cannot be expressed on the fallback path.
        //
        // - RECORDING: the fullscreen window must GO AWAY entirely. It would sit inside
        //   the portal's own recording of the monitor AND swallow every click meant for
        //   the desktop being recorded. The session tray (`begin_recording_tray`, already
        //   armed by the caller) is the stop/pause control, the same shape as an
        //   overlay-less immediate recording.
        // - COUNTDOWN (DRAGON-563, reopened): the window goes away too, tray or NO tray.
        //   It has no live desktop behind it, so the timer counted down over a gray sheet
        //   (the owner's third live test), and it would sit inside a delayed capture the
        //   delay exists to rearrange the screen for. The countdown tray
        //   (`enter_countdown`, minted by the caller) carries the remaining seconds in
        //   its icon and the cancel in its menu. The polish round KEPT the window when no
        //   tray host answered ("a gray-but-visible timer beats an invisible one") — the
        //   fourth sandbox test disproved that: child trays can fail to register where
        //   the resident's succeeds, and the owner hit the gray sheet on every delayed
        //   capture, image and video alike. So the fallback path never mints the window
        //   countdown at all; with no tray the countdown is invisible (a warn names it,
        //   `enter_countdown`) and still fires + cancels on schedule.
        if self.overlay_fallback_active() {
            return if self.recording.is_some() || self.countdown.is_some() {
                Task::batch(self.destroy_surfaces())
            } else {
                self.mint_fallback_window()
            };
        }
        let plans: Vec<(OutputHandle, window::Id, window::Id, Option<cosmic::iced::Rectangle>)> = self
            .outputs
            .iter()
            .map(|o| {
                let zone = self.toolbar_layout(o).map(|(r, _)| r);
                (o.output.clone(), o.id, window::Id::unique(), zone)
            })
            .collect();
        let mut cmds = Vec::new();
        for (output, old_id, new_id, zone) in plans {
            cmds.push(super::shell::close_surface(old_id));
            if let Some(o) = self.outputs.iter_mut().find(|o| o.output == output) {
                o.id = new_id;
            }
            // With the controls in the system tray there's no in-frame toolbar, so the
            // overlay is fully click-through (empty input zone — no invisible clickable
            // rect stealing input) and takes NO keyboard interactivity at all — the
            // recorded desktop keeps completely normal focus. Recording control is
            // the tray menu (plus portal GlobalShortcuts where the desktop ships
            // them, delivered focus-free regardless of our surfaces). This mode
            // HISTORICALLY grabbed the keyboard (Exclusive) for the hotkeys, which
            // held keyboard focus hostage from every window for the whole recording
            // (DRAGON-109) — never again. In-frame recording keeps OnDemand (the
            // toolbar takes focus on click) so its hotkeys work after a click while
            // typing in the recorded app isn't captured.
            // DRAGON-172: gate on `tray_hides_toolbar`, NOT `tray.is_some()` — a macOS
            // daemon relay in toolbar-placement mode keeps the in-frame toolbar, so the
            // overlay must keep the toolbar's input zone (not go fully click-through).
            let tray = self.tray_hides_toolbar;
            let input_zone = if tray {
                Some(Vec::new())
            } else {
                Some(zone.map(|r| vec![r]).unwrap_or_default())
            };
            cmds.push(self.overlay_surface(output, new_id, input_zone, !tray));
        }
        Task::batch(cmds)
    }

    /// macOS: the overlay windows stay up (`view_window` switches to the countdown /
    /// recording chip off state), but the WINDOWS must stop eating input so the desktop
    /// underneath is usable (DRAGON-151): make every overlay click-through (iced mouse
    /// passthrough → winit cursor-hittest → `NSWindow.ignoresMouseEvents`). AppKit has
    /// no per-rect input region, so the toolbar chip stays reachable via a poll
    /// (`sub_passthrough`) that re-solidifies just the overlay whose chip rect the
    /// pointer is over.
    ///
    /// Windows (DRAGON-276 root cause): the overlays likewise stay up, and the SAME
    /// poll shape applies — every overlay window goes click-through here
    /// (`WS_EX_TRANSPARENT|WS_EX_LAYERED` via [`set_click_through`], matched by title
    /// like `place_overlay`), and `passthrough_poll` re-solidifies the hovered chip.
    /// Win32 has no per-rect input region either, so the mac poll is the exact analog.
    #[cfg(not(target_os = "linux"))]
    #[cfg_attr(
        any(target_os = "macos", target_os = "windows"),
        allow(clippy::needless_return)
    )]
    pub(super) fn recreate_active_overlays(&mut self) -> Task<cosmic::Action<Msg>> {
        #[cfg(target_os = "macos")]
        {
            self.passthrough_active = true;
            self.passthrough_solid = None;
            return Task::batch(
                self.outputs
                    .iter()
                    .map(|o| window::enable_mouse_passthrough(o.id)),
            );
        }
        #[cfg(target_os = "windows")]
        {
            self.passthrough_active = true;
            self.passthrough_solid = None;
            for o in &self.outputs {
                crate::platform::windows::window::set_click_through(&o.name, true);
            }
            return Task::none();
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        Task::none()
    }

    /// macOS (DRAGON-151): one `sub_passthrough` tick — find the overlay whose
    /// toolbar chip is under the pointer and make just that window solid (mouse
    /// passthrough OFF); the previously solid one (if different) goes back to
    /// click-through. No hover change = no tasks.
    #[cfg(target_os = "macos")]
    pub(super) fn passthrough_poll(&mut self) -> Task<cosmic::Action<Msg>> {
        if !self.passthrough_active {
            return Task::none();
        }
        let (px, py) = crate::platform::mac::global_pointer_position();
        let hovered = self.outputs.iter().find_map(|o| {
            let (r, _) = self.toolbar_layout(o)?;
            // Global pointer (CAPTURE space) against the toolbar rect (POINTS) — one
            // crossing, through this output's bridge (DRAGON-448). The identity on macOS,
            // where the two spaces coincide.
            let (lx, ly) = o.units().to_point((px, py));
            r.contains(cosmic::iced::Point::new(lx, ly)).then_some(o.id)
        });
        // DRAGON-691: the same dance, one surface richer. The ink surface takes the pointer
        // everywhere it is armed EXCEPT over the toolbar, where the controls must win, so it
        // is the exact complement of the answer above. AppKit has no per-rect input region
        // (which is why this poll exists at all), so a whole-window flip is the only way to
        // say it, and the ink surface covers the display it is on.
        //
        // Computed BEFORE the unchanged-hover early return below, because the arm state can
        // change without the hover changing: disarming a tool while the pointer sits
        // somewhere neutral must still let go of the screen.
        let ink_pass = !self.ink_drawing_armed() || hovered.is_some();
        let ink_task = self.set_ink_passthrough(ink_pass);
        if hovered == self.passthrough_solid {
            return ink_task;
        }
        let mut cmds = vec![ink_task];
        if let Some(prev) = self.passthrough_solid.take() {
            cmds.push(window::enable_mouse_passthrough(prev));
        }
        if let Some(id) = hovered {
            cmds.push(window::disable_mouse_passthrough(id));
            self.passthrough_solid = Some(id);
        }
        Task::batch(cmds)
    }

    /// Windows (DRAGON-276): the mac hover poll, Win32 form — one `sub_passthrough`
    /// tick while the countdown/recording overlays are click-through. Find the overlay
    /// whose toolbar chip is under the pointer (cursor mapped into the overlay's
    /// LOGICAL space by the platform helper, compared against the same
    /// `toolbar_layout` rect the view draws) and make just that window solid again;
    /// the previously solid one (if different) goes back to click-through. The Win32
    /// ex-style flip is synchronous, so no tasks are minted.
    #[cfg(target_os = "windows")]
    pub(super) fn passthrough_poll(&mut self) -> Task<cosmic::Action<Msg>> {
        if !self.passthrough_active {
            return Task::none();
        }
        let hovered = self.outputs.iter().find_map(|o| {
            let (r, _) = self.toolbar_layout(o)?;
            let (lx, ly) =
                crate::platform::windows::window::cursor_in_window_logical(&o.name)?;
            r.contains(cosmic::iced::Point::new(lx, ly)).then_some(o.id)
        });
        // DRAGON-691: the ink surface is the exact complement of the toolbar's answer: it
        // takes the pointer wherever a tool is armed except over the controls. Win32 has no
        // per-rect input region either, so this is the same whole-window `WS_EX_TRANSPARENT`
        // flip the overlays use. Computed before the unchanged-hover return below, because
        // disarming a tool must let go of the screen even if the pointer never moved.
        let ink_pass = !self.ink_drawing_armed() || hovered.is_some();
        let _ = self.set_ink_passthrough(ink_pass);
        if hovered == self.passthrough_solid {
            return Task::none();
        }
        if let Some(prev) = self.passthrough_solid.take()
            && let Some(o) = self.outputs.iter().find(|o| o.id == prev)
        {
            crate::platform::windows::window::set_click_through(&o.name, true);
        }
        if let Some(id) = hovered {
            if let Some(o) = self.outputs.iter().find(|o| o.id == id) {
                crate::platform::windows::window::set_click_through(&o.name, false);
            }
            self.passthrough_solid = Some(id);
        }
        Task::none()
    }


    /// Destroy the capture overlay surfaces while keeping the tracked outputs.
    /// The overlay is a `Layer::Overlay` surface, so it stacks *above* the
    /// settings toplevel — hide it while settings is open. Closing settings ends
    /// the instance, so the overlay is never recreated afterwards.
    #[cfg(target_os = "linux")] // macOS hands settings off to a fresh process (DRAGON-153)
    pub(super) fn hide_overlays(&mut self) -> Task<cosmic::Action<Msg>> {
        // Through the id-aware helper (`lab/flatpak`): the fallback toplevel closes as a
        // window and the placeholder entries close as nothing. Clearing `fallback_window`
        // after building the tasks marks the close as OUR OWN, so its `Closed` echo does
        // not read as an out-of-band loss and tear down the settings window it yielded to.
        let cmds: Vec<_> = self
            .outputs
            .iter()
            .map(|o| self.close_overlay_surface(o.id))
            .collect();
        self.fallback_window = None;
        Task::batch(cmds)
    }

    /// Windows: destroy the capture overlay surfaces when settings opens — the Linux
    /// `hide_overlays` behaviour (DRAGON-233 fix 2). The capture overlays are
    /// always-on-top `HWND_TOPMOST` windows, so a settings window opened from the
    /// in-overlay gear would be minted BEHIND them and never seen — the user's "gear
    /// flashes, settings never appears, process seems stuck" report. Closing them hands
    /// settings the screen. Closing settings ends the instance, so the overlays are
    /// never recreated; the hidden bootstrap window keeps the event loop alive and
    /// `WindowClosed` on an overlay id is a no-op, so the process does NOT exit here.
    /// `self.outputs` is kept (like Linux) — the ids are simply never addressed again.
    #[cfg(target_os = "windows")]
    pub(super) fn hide_overlays(&mut self) -> Task<cosmic::Action<Msg>> {
        let cmds: Vec<_> = self
            .outputs
            .iter()
            .map(|o| super::shell::close_surface(o.id))
            .collect();
        // DRAGON-437: `self.outputs` is deliberately KEPT here (see the doc above), so the
        // finalize driver's "any output unplaced" condition would still hold and it would go
        // on hammering `find_by_title` against HWNDs that are being destroyed, then report a
        // spurious give-up — over a settings window the user opened on purpose.
        self.stop_overlay_finalize();
        Task::batch(cmds)
    }

    /// Recreate every overlay surface fully interactive (full input zone +
    /// picking-phase keyboard). Used to return to region select after a countdown,
    /// which had recreated the surfaces click-through. The countdown is already
    /// cleared by the caller, so this mints the picking phase's EXCLUSIVE keyboard
    /// (DRAGON-228) — Escape works again without a focusing click.
    #[cfg(target_os = "linux")]
    pub(super) fn restore_interactive_overlays(&mut self) -> Task<cosmic::Action<Msg>> {
        // `lab/flatpak`: the fallback toplevel is never recreated click-through, so
        // "restore" here means only "bring the selection window back if a portal dialog
        // yielded it" (idempotent when it is already up). Re-minting layer surfaces
        // would only re-note OverlayNeverShown against a session that is working fine.
        //
        // With NO seed grant there is nothing to restore TO: this is a Window/Monitor
        // LAUNCH (daemon `--window` / `--monitor`) whose portal dialog was dismissed,
        // and the process has no surface at all. Leaving it running would be an
        // invisible zombie, so the dismissal is the session's Cancelled ending.
        if self.overlay_fallback_active() {
            if self.fallback_grant.is_some() {
                return self.mint_fallback_window();
            }
            return self.teardown();
        }
        let kb = self.overlay_keyboard_interactivity();
        let plans: Vec<(OutputHandle, window::Id, window::Id)> = self
            .outputs
            .iter()
            .map(|o| (o.output.clone(), o.id, window::Id::unique()))
            .collect();
        let mut cmds = Vec::new();
        for (output, old_id, new_id) in plans {
            cmds.push(super::shell::close_surface(old_id));
            if let Some(o) = self.outputs.iter_mut().find(|o| o.output == output) {
                o.id = new_id;
            }
            cmds.push(super::shell::overlay_surface_with(output, new_id, None, kb));
        }
        Task::batch(cmds)
    }

    /// macOS/Windows: undo `recreate_active_overlays`' click-through — every overlay
    /// solid and interactive again for region select (a no-op on windows that were
    /// never made passthrough).
    #[cfg(not(target_os = "linux"))]
    #[cfg_attr(
        any(target_os = "macos", target_os = "windows"),
        allow(clippy::needless_return)
    )]
    pub(super) fn restore_interactive_overlays(&mut self) -> Task<cosmic::Action<Msg>> {
        #[cfg(target_os = "macos")]
        {
            self.passthrough_active = false;
            self.passthrough_solid = None;
            return Task::batch(
                self.outputs
                    .iter()
                    .map(|o| window::disable_mouse_passthrough(o.id)),
            );
        }
        #[cfg(target_os = "windows")]
        {
            self.passthrough_active = false;
            self.passthrough_solid = None;
            for o in &self.outputs {
                crate::platform::windows::window::set_click_through(&o.name, false);
            }
            return Task::none();
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        Task::none()
    }

    /// Destroy the overlay surfaces but KEEP `self.outputs`, so the overlay can be
    /// recreated after a portal dialog (unlike `destroy_surfaces`, which clears them).
    /// Linux-only: the sole caller is `request_pipewire` (the xdg-portal cast path).
    #[cfg(target_os = "linux")]
    pub(super) fn yield_overlays(&mut self) -> Vec<Task<cosmic::Action<Msg>>> {
        // `lab/flatpak`: close the fallback toplevel for the dialog's duration too, for
        // the same reason the layer path yields, plus one of its own: a mode toggle
        // leaves the overlay in the Monitor/Window view while the dialog is up, and on
        // this path that view would be a CLICKABLE native picker whose commit cannot
        // succeed (no native capture). The frozen frame and the seed grant survive, so
        // the cancel path re-mints the window (`mint_fallback_window`) with the backdrop
        // intact.
        let cmds = self
            .outputs
            .iter()
            .map(|o| self.close_overlay_surface(o.id))
            .collect();
        if self.overlay_fallback_active() {
            self.fallback_window = None;
        }
        cmds
    }

    #[cfg(target_os = "linux")]
    /// Linux: mint the interactive picker overlays for every registered output
    /// — the fallback when a DEFERRED immediate capture couldn't resolve a target (the
    /// deferral suppressed the per-output picker mint in `on_output`). Mirrors that mint: the
    /// picking phase takes Exclusive keyboard, else OnDemand.
    #[cfg(target_os = "linux")]
    pub(super) fn mint_startup_pickers(&mut self) -> Task<cosmic::Action<Msg>> {
        // `lab/flatpak`: an unresolved immediate capture degrades into the fallback
        // selector on this path: the layer surfaces below cannot exist, so kick the
        // seed-time portal request instead (once; a repeat means it is already
        // running). Same launch-mode dispatch as `on_output`'s seed.
        if self.overlay_fallback_active() {
            if !self.fallback_seed_kicked {
                self.fallback_seed_kicked = true;
                if let Some(task) =
                    self.portal_for_mode(self.mode, super::portal::RequestOrigin::LaunchSeed)
                {
                    return task;
                }
                return self.request_fallback_cast(super::portal::RequestOrigin::LaunchSeed);
            }
            return Task::none();
        }
        let kb = self.overlay_keyboard_interactivity();
        let plans: Vec<(OutputHandle, window::Id)> =
            self.outputs.iter().map(|o| (o.output.clone(), o.id)).collect();
        Task::batch(
            plans
                .into_iter()
                .map(|(output, id)| super::shell::overlay_surface_with(output, id, None, kb)),
        )
    }

    // Wayland `OutputEvent` hotplug handler — Linux-only (macOS/Windows seed outputs via
    // `seed_outputs_mac`). Uses Linux-gated `OutputEvent` + `shell::overlay_surface_with` +
    // `overlay_keyboard_interactivity`, so the DEFINITION must be gated too, not just its caller
    // (`update_window_chrome`'s `WindowChromeMsg::Output` arm) — otherwise it still compiles on
    // macOS and fails to resolve those Linux-only items.
    #[cfg(target_os = "linux")]
    pub(super) fn on_output(&mut self, ev: OutputEvent, output: OutputHandle) -> Task<cosmic::Action<Msg>> {
        // `settings` is a standalone window with no capture overlays.
        if self.settings.only {
            return Task::none();
        }
        // DRAGON-680: `color --viewer` likewise. The same guard as the `seed_outputs_mac`
        // twin above, wired at BOTH seeds so the flag cannot mean different things per
        // platform (the rule `preview_mode` already follows here).
        if self.palette_viewer {
            return Task::none();
        }
        match ev {
            OutputEvent::Created(Some(info))
                if info.name.is_some()
                    && info.logical_size.is_some()
                    && info.logical_position.is_some() =>
            {
                let (lw, lh) = info.logical_size.unwrap();
                let (lx, ly) = info.logical_position.unwrap();
                // The output's buffer scale (physical / logical) — the current mode's
                // physical width over the logical width, so it captures COSMIC's
                // FRACTIONAL scaling (1.5×) too, not just the integer `scale_factor`.
                // `1.0` when the mode/logical isn't advertised (the 1×, byte-identical
                // fallback). Cached with the capture output so the windowed preview opens
                // at the grab's true on-screen size on scaled displays (DRAGON-221).
                let scale = info
                    .modes
                    .iter()
                    .find(|m| m.current)
                    .map(|m| m.dimensions.0)
                    .filter(|&pw| pw > 0 && lw > 0)
                    .map(|pw| pw as f32 / lw as f32)
                    .filter(|s| s.is_finite() && *s >= 1.0)
                    .unwrap_or(1.0);
                // `editor <file>`: no capture overlays — open the preview on the active
                // output once outputs exist, then ignore the rest. (The surface targets
                // the active monitor itself; we don't need this event's specific output.)
                if self.preview_mode {
                    // DRAGON-427: see the `seed_outputs_mac` twin above. Never taken on
                    // Linux today (nothing spawns an editor child there), but wired at both
                    // seeds so the flag cannot mean different things per platform.
                    if let Some(req) = self.startup_handoff.take() {
                        return self.open_handoff_preview(&req).unwrap_or_else(Task::none);
                    }
                    if let Some((path, is_video)) = self.startup_preview.take() {
                        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        return self.open_external_preview(path, size, is_video);
                    }
                    return Task::none();
                }
                if self.outputs.iter().any(|o| o.output == output) {
                    return Task::none();
                }
                let id = window::Id::unique();
                self.outputs.push(OutputState {
                    output: output.clone(),
                    id,
                    name: info.name.unwrap(),
                    logical_pos: (lx, ly),
                    logical_size: (lw as u32, lh as u32),
                    // DRAGON-448: on Linux the compositor sizes the layer surface in the
                    // SAME logical space `logical_size` is reported in, so capture space
                    // and point space already coincide — the identity, always. (This is
                    // NOT `scale` below: that is the output's BUFFER scale, which the
                    // windowed preview uses to undo a capture's physical pixels.)
                    point_scale: 1.0,
                    #[cfg(target_os = "linux")]
                    scale,
                    // Identity until this entry becomes the fallback toplevel AND its
                    // resize event reports the window's real size (`lab/flatpak`);
                    // permanently None on a layer-shell session.
                    #[cfg(target_os = "linux")]
                    fallback_win_size: None,
                    // Never taken on Linux (this whole fn is cfg(linux) and the field is
                    // cfg(not(linux))); kept in step with the struct so the two cannot drift.
                    #[cfg(not(target_os = "linux"))]
                    placed: std::cell::Cell::new(false),
                });
                // Arm the button meters now that an output exists — the Linux twin of
                // `seed_overlays_mac`'s call, and until DRAGON-457 the parity that side
                // already claimed to have.
                //
                // A launch that STARTS in video kind (`record`, a bound recording hotkey,
                // an immediate `--active-monitor --video`) sets `self.kind` at init and
                // never passes through `SetKind`, which off this seam is the only thing on
                // Linux that calls `sync_meters`. So the mic and system meters were never
                // spawned at all, `mic_level`/`sys_level` sat at 0.0, and both buttons
                // stayed flat for the WHOLE session — no green behind the icons while
                // recording, whatever the microphone was doing. Only a mid-session toggle
                // brought them to life. Idempotent, so the later output events and any
                // toggle are all no-ops.
                self.sync_meters();
                // Linux: a picker-free IMMEDIATE capture (`--active-window` /
                // `--active-monitor`). This event carries only ONE output, but the capture's
                // cursor-output probe + the post-capture preview need the COMPLETE output list
                // (to resolve the cursor's monitor + open/size the preview there). So DEFER: on
                // the FIRST such event, schedule `RunImmediate` a short settle later — the rest
                // of the outputs register into `self.outputs` in the meantime — and mint NO
                // picker overlay while it is pending. `immediate_kicked` makes the kick
                // one-shot; later output events just register (below). macOS/Windows resolve
                // immediately in `seed_outputs_mac` (they read a real global cursor position).
                // DRAGON-698: `pending_immediate` keeps the suppression while a deferred
                // immediate capture counts down — `startup_immediate` was already spent by
                // then, and a hotplugged output must not mint a picker under the countdown.
                #[cfg(target_os = "linux")]
                if self.startup_immediate.is_some() || self.pending_immediate.is_some() {
                    if !self.immediate_kicked {
                        self.immediate_kicked = true;
                        return Task::perform(
                            async {
                                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                            },
                            |()| cosmic::Action::App(Msg::Capture(CaptureMsg::RunImmediate)),
                        );
                    }
                    // Already kicked — this output only needed registering (done above). Do
                    // NOT mint a picker while the deferred immediate capture is pending.
                    return Task::none();
                }
                // `lab/flatpak`: the portal-frozen FALLBACK seeding. The layer surface
                // below cannot exist (cosmic-comp hides `zwlr_layer_shell_v1` from
                // sandboxed clients; mutter never implemented it), so this path records
                // the output's GEOMETRY only (no surface, and no OverlayNeverShown note
                // for a session that is about to work) and kicks the ONE seed-time
                // portal request on the first qualifying event.
                //
                // The kick honors the LAUNCH MODE (the daemon's Capture Window /
                // Capture Monitor entries spawn `--window` / `--monitor`): those go
                // STRAIGHT to the portal picker of the matching source and deliver
                // through the normal held-stream path, with no region overlay and no
                // mode rewrite, exactly like the in-overlay mode toggle. Only a
                // Region launch (`portal_for_mode` answers None there) seeds the
                // frozen selection overlay, whose grant handler
                // (`on_fallback_cast_ready` → `on_fallback_frozen_ready`) freezes the
                // granted monitor and mints the single fullscreen toplevel. Later
                // output events land in the registration above, which is exactly what
                // the grants' re-anchor and `region_clamped` read.
                if self.overlay_fallback_active() {
                    if !self.fallback_seed_kicked {
                        self.fallback_seed_kicked = true;
                        if let Some(task) =
                            self.portal_for_mode(self.mode, super::portal::RequestOrigin::LaunchSeed)
                        {
                            return task;
                        }
                        return self.request_fallback_cast(super::portal::RequestOrigin::LaunchSeed);
                    }
                    return Task::none();
                }
                // DRAGON-718: a pinned monitor/window launch whose backend choice is the
                // PORTAL mints nothing yet. Minting here is what silently committed such a
                // launch to native capture: these surfaces ARE the native picker, and once
                // they exist the portal is never asked. The seed is settled by the probe
                // answer (`PipewireProbed`) or by its own bounded deadline
                // (`PortalSeedDeadline`), and whichever arrives first mints these or
                // dispatches the portal picker instead. The output is already registered
                // above, which is what those handlers need.
                //
                // DRAGON-732: ask the SEED, not "is a wait still pending". A launch the
                // portal is picking for mints nothing for the life of that request, and
                // that is the only reading which survives the probe answering: on this
                // desktop the outputs qualify AFTER it does, every time, so the old
                // is-still-waiting test let each of them mint a picker beside the portal's
                // own dialog. `on_pipewire_cast_ready` puts the seed back to `Native` when
                // the request answers, so a cancelled dialog can mint again.
                if !self.portal_seed.mints_native_pickers() {
                    return Task::none();
                }
                // No auto-seeded region: monitors without a region show a "begin
                // drawing" hint instead, and the user draws where they want.
                // Full-input overlay for the interactive UI. DRAGON-228: the picking
                // phase mints EXCLUSIVE keyboard (Escape and the overlay shortcuts
                // work without a focusing click — cosmic-comp never auto-focuses
                // OnDemand layers); non-picking phases mint OnDemand as before.
                let kb = self.overlay_keyboard_interactivity();
                super::shell::overlay_surface_with(output, id, None, kb)
            }
            OutputEvent::Removed => {
                if let Some(pos) = self.outputs.iter().position(|o| o.output == output) {
                    let st = self.outputs.remove(pos);
                    // Through the id-aware helper (`lab/flatpak`): on the fallback path a
                    // placeholder entry has no surface to destroy, and the granted
                    // output's entry is a plain window.
                    self.close_overlay_surface(st.id)
                } else {
                    Task::none()
                }
            }
            _ => Task::none(),
        }
    }
}

