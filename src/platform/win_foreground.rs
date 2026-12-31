//! Portable Windows foreground rules: the PURE decisions behind "a capture must not take a
//! fullscreen game out of front", with no Win32 in sight, so every host unit-tests them (the
//! `win_diag` pattern). The effectful reads stay in the Windows plugin
//! (`wm/foreground.rs`).
//!
//! # The problem
//!
//! A fullscreen game minimizes itself when it loses the keyboard focus. GLFW does it on
//! `WM_KILLFOCUS` ("auto iconify"), and SDL and exclusive-fullscreen DirectX games do the
//! same. Our capture overlay used to take the foreground as it was shown, so pressing the
//! capture shortcut over Minecraft put Minecraft on the taskbar.
//!
//! # The rule
//!
//! What is in front as the capture launches decides ([`FrontApp`]):
//!
//! * **No fullscreen application.** The overlay activates and has the ordinary keyboard.
//! * **Fullscreen and composited** (borderless). No capture surface of ours may ever be
//!   activated. The picker's keys are system-wide hotkeys instead.
//! * **Exclusive fullscreen.** The overlay activates, as it always did. The game minimizes.
//!
//! macOS and Linux shipped the middle rule first (`capture_flow::overlay_keyboard` is the
//! Linux one).
//!
//! # Why exclusive fullscreen is left alone: the measurements
//!
//! Measured on Windows 11 26200 with an NVIDIA card, over fullscreen Minecraft (GLFW). In
//! exclusive fullscreen the driver shows the game's own frames and the desktop compositor
//! is bypassed. `SHQueryUserNotificationState` tells the cases apart: 3
//! (`QUNS_RUNNING_D3D_FULL_SCREEN`) for that game, 2 (`QUNS_BUSY`) for a borderless
//! fullscreen window, 5 otherwise.
//!
//! Dead ends, already run. Do not repeat them:
//!
//! * **Our overlay, shown without activating it.** The game stays up, and the overlay is
//!   above it in the window order and takes the mouse, but it is never drawn. The user gets
//!   an invisible picker that holds every picker key.
//! * **An opaque, non-layered, topmost helper window.** Never drawn either, so this is not
//!   about how our overlay paints.
//! * **Making the game's window one pixel shorter.** The overlay does become visible, but the
//!   game leaves its own fullscreen mode. The owner rejected it. We never touch the geometry
//!   of another application's window.
//!
//! **Known limit:** over an exclusive fullscreen game the picker still takes the focus and
//! the game minimizes. Borderless fullscreen does not, and neither do the immediate
//! captures, which show no picker (`target_needs_raise` keeps those from raising a game
//! that is already in front).

/// A window rectangle as `(left, top, right, bottom)`, in physical pixels.
pub type Edges = (i32, i32, i32, i32);

/// Plain facts about the foreground window, read once by the Windows plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows plugin fills one in
pub struct ForegroundFacts {
    /// The window's own rectangle.
    pub window: Edges,
    /// The whole rectangle of the monitor it is on, taskbar included.
    pub monitor: Edges,
    /// It belongs to this application: this process, or another run of the same program.
    pub ours: bool,
    /// It is the desktop, a taskbar or another system surface ([`is_shell_class`]).
    pub shell: bool,
    /// The window manager calls it maximized.
    pub maximized: bool,
    /// It has an ordinary window frame: a caption, or a sizing border.
    pub framed: bool,
    /// It is visible and not minimized.
    pub on_screen: bool,
}

/// Is a fullscreen application in front?
///
/// True for exclusive fullscreen and for borderless fullscreen, because both are a window
/// that covers its whole monitor. Covering is "at least as large as", not "equal to": some
/// games make the window a pixel larger than the monitor to stay out of exclusive mode.
///
/// A MAXIMIZED window can cover the whole monitor too, when its taskbar is hidden or on
/// another display. It is refused while it still has an ordinary frame. The frame term is
/// needed because "maximized" alone is not enough: a GLFW game that was maximized before it
/// went fullscreen drops its frame and keeps the maximized style bit.
///
/// Pure, and unit-tested.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn fullscreen_app_in_front(f: &ForegroundFacts) -> bool {
    let (wl, wt, wr, wb) = f.window;
    let (ml, mt, mr, mb) = f.monitor;
    let monitor_is_real = mr > ml && mb > mt;
    let covers = wl <= ml && wt <= mt && wr >= mr && wb >= mb;
    let ordinary_maximized = f.maximized && f.framed;
    f.on_screen && !f.ours && !f.shell && !ordinary_maximized && monitor_is_real && covers
}

/// Is `class` a system surface rather than an application?
///
/// The desktop (`Progman`, `WorkerW`) covers the monitor exactly and is in front whenever
/// nothing else is, so without this every capture from an empty desktop would count as a
/// game. The rest are the taskbars, Task View and Alt+Tab, and the bare `CoreWindow`
/// surfaces (Start, Search), which can also fill a monitor. A store application is not
/// caught by that last one: its top-level window is an `ApplicationFrameWindow`.
///
/// Pure, and unit-tested.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_shell_class(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "MultitaskingViewFrame"
            | "XamlExplorerHostIslandWindow"
            | "Windows.UI.Core.CoreWindow"
    )
}

/// `QUNS_RUNNING_D3D_FULL_SCREEN`: what `SHQueryUserNotificationState` answers while an
/// exclusive fullscreen application is running.
#[cfg_attr(not(windows), allow(dead_code))]
pub const QUNS_EXCLUSIVE_FULLSCREEN: i32 = 3;

/// What is in front as the capture launches, as far as our overlay is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum FrontApp {
    /// No fullscreen application.
    Ordinary,
    /// A fullscreen application the desktop compositor still draws, so an overlay that is
    /// not activated can be seen over it.
    CompositedFullscreen,
    /// A fullscreen application that bypasses the compositor. Nothing of ours is drawn over
    /// it until it loses the foreground.
    ExclusiveFullscreen,
}

impl FrontApp {
    /// Must our capture surfaces leave the foreground where it is, and take the picker's
    /// keys as hotkeys? Only when the overlay can be seen without the foreground.
    ///
    /// Pure, and unit-tested.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn keeps_foreground(self) -> bool {
        self == FrontApp::CompositedFullscreen
    }

    /// Must the region picker draw over the launch-time still, and deliver a crop of it,
    /// whatever the user's freeze preference says? Only over exclusive fullscreen.
    ///
    /// There the overlay has to take the foreground to be seen at all, and the game
    /// minimizes the moment it does. Measured live with the preference off: the picker
    /// came up over the bare desktop, and a live grab at confirm would have delivered the
    /// desktop too. The still was taken before any of that, so it is the only picture of
    /// the game this session will ever have.
    ///
    /// Pure, and unit-tested.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn forces_frozen_backdrop(self) -> bool {
        self == FrontApp::ExclusiveFullscreen
    }
}

/// The three-way rule (see the module doc). `quns` is the raw answer of
/// `SHQueryUserNotificationState`, or `None` when it could not be read.
///
/// Unreadable counts as exclusive. The two mistakes are not equal: a minimized game is
/// today's behaviour, and an invisible picker that holds the user's keys is worse.
///
/// Pure, and unit-tested.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn classify_front(facts: Option<&ForegroundFacts>, quns: Option<i32>) -> FrontApp {
    if !facts.is_some_and(fullscreen_app_in_front) {
        return FrontApp::Ordinary;
    }
    match quns {
        Some(QUNS_EXCLUSIVE_FULLSCREEN) | None => FrontApp::ExclusiveFullscreen,
        Some(_) => FrontApp::CompositedFullscreen,
    }
}

/// How a natively placed overlay window treats the foreground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum OverlayActivation {
    /// Take the foreground as it is shown. It gets the keyboard.
    Activate,
    /// Do not take the foreground as it is shown. A click may still activate it.
    ShowInactive,
    /// Never take the foreground, not on show and not on a click (`WS_EX_NOACTIVATE`).
    Never,
}

impl OverlayActivation {
    /// Does the first show take the foreground?
    ///
    /// Pure, and unit-tested.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn activates_on_show(self) -> bool {
        self == OverlayActivation::Activate
    }

    /// Does the window carry `WS_EX_NOACTIVATE`?
    ///
    /// Pure, and unit-tested.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn refuses_activation(self) -> bool {
        self == OverlayActivation::Never
    }
}

/// How a capture surface of ours treats the foreground.
///
/// `normally` is what that surface does on an ordinary capture. When the application in
/// front must keep the foreground ([`FrontApp::keeps_foreground`]) the answer is
/// [`OverlayActivation::Never`] whatever that was, since a surface that activates on a click
/// is the same focus loss one step later.
///
/// Pure, and unit-tested.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn capture_surface_activation(
    front: FrontApp,
    normally: OverlayActivation,
) -> OverlayActivation {
    if front.keeps_foreground() { OverlayActivation::Never } else { normally }
}

/// Does the window about to be photographed have to be raised first?
///
/// Not when it already holds the foreground. Raising it anyway attaches our input queue to
/// its thread and asks for the foreground again, which a fullscreen game can answer by
/// minimizing. The two are window handles as numbers, and `0` means "no foreground window",
/// which never counts as the target.
///
/// Pure, and unit-tested.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn target_needs_raise(foreground: isize, target: isize) -> bool {
    foreground == 0 || foreground != target
}

#[cfg(test)]
mod fullscreen_tests {
    use super::*;

    const MONITOR: Edges = (0, 0, 2560, 1440);

    /// A borderless or exclusive fullscreen game: frameless, exactly the monitor.
    fn game() -> ForegroundFacts {
        ForegroundFacts {
            window: MONITOR,
            monitor: MONITOR,
            ours: false,
            shell: false,
            maximized: false,
            framed: false,
            on_screen: true,
        }
    }

    #[test]
    fn a_window_that_covers_its_monitor_is_fullscreen() {
        assert!(fullscreen_app_in_front(&game()));
        // On a monitor left of the primary one, where the coordinates are negative.
        let left = (-1920, 200, 0, 1280);
        assert!(fullscreen_app_in_front(&ForegroundFacts {
            window: left,
            monitor: left,
            ..game()
        }));
        // One pixel taller than the monitor, a common way to stay out of exclusive mode.
        assert!(fullscreen_app_in_front(&ForegroundFacts { window: (0, 0, 2560, 1441), ..game() }));
    }

    #[test]
    fn a_maximized_ordinary_window_is_not_fullscreen() {
        // With a taskbar it stops short of the bottom edge.
        let with_taskbar = ForegroundFacts {
            window: (-8, -8, 2568, 1400),
            maximized: true,
            framed: true,
            ..game()
        };
        assert!(!fullscreen_app_in_front(&with_taskbar));
        // With no taskbar on that monitor it covers everything, and is still ordinary.
        let no_taskbar = ForegroundFacts { window: (-8, -8, 2568, 1448), ..with_taskbar };
        assert!(!fullscreen_app_in_front(&no_taskbar));
    }

    #[test]
    fn a_game_that_was_maximized_before_it_went_fullscreen_still_counts() {
        assert!(fullscreen_app_in_front(&ForegroundFacts { maximized: true, ..game() }));
    }

    #[test]
    fn the_desktop_and_our_own_windows_are_not_a_game() {
        assert!(!fullscreen_app_in_front(&ForegroundFacts { shell: true, ..game() }));
        assert!(!fullscreen_app_in_front(&ForegroundFacts { ours: true, ..game() }));
    }

    #[test]
    fn a_hidden_a_windowed_and_an_unreadable_window_are_not_fullscreen() {
        assert!(!fullscreen_app_in_front(&ForegroundFacts { on_screen: false, ..game() }));
        assert!(!fullscreen_app_in_front(&ForegroundFacts {
            window: (100, 100, 954, 580),
            framed: true,
            ..game()
        }));
        // A failed monitor query leaves zeros, which any window would cover.
        assert!(!fullscreen_app_in_front(&ForegroundFacts { monitor: (0, 0, 0, 0), ..game() }));
    }

    #[test]
    fn a_fullscreen_app_is_split_by_whether_the_compositor_draws_it() {
        let front = |quns| classify_front(Some(&game()), quns);
        assert_eq!(front(Some(3)), FrontApp::ExclusiveFullscreen);
        for composited in [1, 2, 4, 5, 6, 7] {
            assert_eq!(front(Some(composited)), FrontApp::CompositedFullscreen);
        }
        // Unreadable must not risk an overlay nobody can see.
        assert_eq!(front(None), FrontApp::ExclusiveFullscreen);
    }

    #[test]
    fn only_exclusive_fullscreen_forces_the_frozen_backdrop() {
        assert!(FrontApp::ExclusiveFullscreen.forces_frozen_backdrop());
        // A composited game stays on screen, and an ordinary desktop keeps the preference.
        assert!(!FrontApp::CompositedFullscreen.forces_frozen_backdrop());
        assert!(!FrontApp::Ordinary.forces_frozen_backdrop());
    }

    #[test]
    fn without_a_fullscreen_app_the_notification_state_does_not_matter() {
        let windowed = ForegroundFacts { window: (100, 100, 954, 580), ..game() };
        for quns in [None, Some(2), Some(3), Some(5)] {
            assert_eq!(classify_front(Some(&windowed), quns), FrontApp::Ordinary);
            assert_eq!(classify_front(None, quns), FrontApp::Ordinary);
        }
    }

    #[test]
    fn shell_classes_are_told_apart_from_applications() {
        for class in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "MultitaskingViewFrame",
            "XamlExplorerHostIslandWindow",
            "Windows.UI.Core.CoreWindow",
        ] {
            assert!(is_shell_class(class), "{class}");
        }
        for class in ["GLFW30", "SDL_app", "UnrealWindow", "ApplicationFrameWindow", ""] {
            assert!(!is_shell_class(class), "{class}");
        }
    }
}

#[cfg(test)]
mod activation_tests {
    use super::*;

    #[test]
    fn a_composited_fullscreen_app_forbids_every_kind_of_activation() {
        for normally in [
            OverlayActivation::Activate,
            OverlayActivation::ShowInactive,
            OverlayActivation::Never,
        ] {
            let got = capture_surface_activation(FrontApp::CompositedFullscreen, normally);
            assert_eq!(got, OverlayActivation::Never);
            assert!(!got.activates_on_show() && got.refuses_activation());
        }
    }

    #[test]
    fn every_other_capture_keeps_what_the_surface_did_before() {
        // Exclusive fullscreen is one of them: an overlay that is not activated is invisible
        // there.
        for front in [FrontApp::Ordinary, FrontApp::ExclusiveFullscreen] {
            assert!(!front.keeps_foreground());
            for normally in [OverlayActivation::Activate, OverlayActivation::ShowInactive] {
                let got = capture_surface_activation(front, normally);
                assert_eq!(got, normally);
                assert!(!got.refuses_activation());
            }
        }
        assert!(OverlayActivation::Activate.activates_on_show());
        assert!(!OverlayActivation::ShowInactive.activates_on_show());
    }

    #[test]
    fn a_target_that_already_holds_the_foreground_is_not_raised() {
        assert!(!target_needs_raise(0x1234, 0x1234));
        assert!(target_needs_raise(0x1234, 0x5678));
        assert!(target_needs_raise(0, 0x5678));
        assert!(target_needs_raise(0, 0));
    }
}
