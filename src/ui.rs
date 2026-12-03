//! The panel, its tray icon and the message loop.
//!
//! Everything runs on one thread. `Ui` methods take `&self`, and no borrow of `state` is held
//! across a call that can send messages back into `window_proc`.

use crate::glass::{self, Area, Backdrop, Canvas, Palette};
use crate::lookup::Sources;
use crate::model::{self, Confirm, Instance, Kind, Outcome, ROWS, Row, Rules, Scan, Status};
use crate::prefs::{Prefs, Startup};
use crate::quota::{self, Failure, Reading, Track};
use crate::win::{self, Me, wide};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Accessibility::CAccPropServices;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::GUID;

const STOP_LIMIT: Duration = Duration::from_secs(5);
const REFRESH_MS: u32 = 2000;
const REFRESH_SLACK_MS: u32 = 100;
const FOCUS_CHECK_MS: u32 = 500;
/// The panel appears this long after launch. Scans and lookups do not wait for it.
const REVEAL_MS: u32 = 500;
/// Windows announces a new wallpaper a little before it has finished putting it up.
const WALL_SETTLE_MS: u32 = 700;
/// At most one repaint of the glass in this time while the panel is dragged.
const DRAG_FRAME: Duration = Duration::from_millis(15);
const TIMER_REFRESH: usize = 1;
const TIMER_FOCUS: usize = 2;
const TIMER_REVEAL: usize = 3;
const TIMER_WALL: usize = 4;

const WM_TRAY: u32 = WM_APP + 1;
const WM_STOPPED: u32 = WM_APP + 2;
const WM_SHOW_PANEL: u32 = WM_APP + 3;
const WM_QUOTA: u32 = WM_APP + 4;

const ID_CANCEL: usize = IDCANCEL as usize;
const ID_END: usize = 100;
const ID_FRONT: usize = 110;
const ID_PICK_DESKTOP: usize = 120;
const ID_PICK_CLI: usize = 121;
const ID_PICK_BOTH: usize = 122;
const ID_CONFIRM: usize = 123;
const ID_QUOTA: usize = 130;
const ID_CLOSE: usize = 140;
const MENU_FRONT: usize = 1;
const MENU_TOGGLE: usize = 2;
const MENU_TOPMOST: usize = 3;
const MENU_STARTUP: usize = 4;
const MENU_QUIT: usize = 5;

// Layout at 96 DPI. A row is inset from the glass, and its content from the row.
const WIDTH: i32 = 376;
const SIDE: i32 = 10;
const LEFT: i32 = 16;
const TEXT: i32 = 32;
const GAP: i32 = 8;
const GROUP_W: i32 = 70;
const FIVE_W: i32 = 54;
const WEEK_W: i32 = 58;
const BUTTON_H: i32 = 28;
const CLOSE_W: i32 = 24;
const LINE_H: i32 = 25;
const SMALL_H: i32 = 15;
const TOP: i32 = 8;
const BOTTOM: i32 = 10;
const HEAD_H: i32 = 28;
const ROW_PAD: i32 = 9;
const ROW_GAP: i32 = 2;
const ROW_RADIUS: i32 = 6;
const DOT: i32 = 8;

// SS_OWNERDRAW: the labels are drawn here too, each in one copy over the glass.
const LABEL: u32 = 0x0D;

pub fn alert(text: &str) {
    // SAFETY: both strings outlive the call.
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide("Rustery Monitor").as_ptr(),
            MB_ICONERROR,
        )
    };
}

struct RowControls {
    /// The dot and the name. Pressing it brings the desktop app to the front.
    name: HWND,
    groups: HWND,
    quota: HWND,
    note: HWND,
    detail: HWND,
    end: HWND,
}

struct Controls {
    heads: [HWND; 2],
    rows: [RowControls; 3],
    prompt: HWND,
    picks: [HWND; 3],
    cancel: HWND,
    confirm: HWND,
    footer: HWND,
    close: HWND,
}

/// What one painted background depends on.
#[derive(Clone, PartialEq)]
struct Painted {
    at: (i32, i32),
    size: (i32, i32),
    raised: Vec<[i32; 4]>,
    palette: Palette,
    wallpaper: u32,
    dpi: i32,
}

/// The painted background, and a brush of it for the controls on top.
struct Glass {
    canvas: Canvas,
    brush: HBRUSH,
    painted: Painted,
}

impl Drop for Glass {
    fn drop(&mut self) {
        // SAFETY: our own brush.
        unsafe { DeleteObject(self.brush) };
    }
}

/// The wallpaper, and when to look at it again.
struct Wall {
    backdrop: Backdrop,
    /// Counts the changes.
    version: u32,
    seen: Option<SystemTime>,
    /// Look once more at the next wakeup, in case Windows was still putting it up.
    again: bool,
    /// Something changed while the panel was hidden.
    stale: bool,
}

#[derive(Clone, Copy)]
struct Fonts {
    small: HFONT,
    body: HFONT,
    strong: HFONT,
    name: HFONT,
    figures: HFONT,
}

impl Fonts {
    const NONE: Self = Self {
        small: null_mut(),
        body: null_mut(),
        strong: null_mut(),
        name: null_mut(),
        figures: null_mut(),
    };
}

/// Where the columns are, as left and right edges at the current scale.
struct Columns {
    group: (i32, i32),
    five: (i32, i32),
    week: (i32, i32),
    action: i32,
    right: i32,
}

/// One line of reset times: the group, then a clock and a weekday for each allowance.
type ResetLine = (&'static str, [(String, String); 2]);

/// Where the controls go, how big that makes the panel, the raised rows, and every row's area.
struct Plan {
    places: Vec<(HWND, RECT)>,
    size: (i32, i32),
    raised: Vec<[i32; 4]>,
    areas: [[i32; 4]; 3],
}

#[derive(Default)]
struct State {
    scan: Scan,
    checked: bool,
    ending: [Option<u64>; 3],
    /// Feedback for a row, and the status it was written against.
    notes: [Option<(String, Status)>; 3],
    confirm: Option<Confirm>,
    next_op: u64,
    tray_ok: bool,
    footer: String,
    /// Where the user put the panel. The real position is this clamped to the work area.
    anchor: (i32, i32),
    moving: bool,
    dpi: i32,
    fronting: Option<(HWND, Instance, Row)>,
    last_focus: Option<HWND>,
    quotas: [Track; 3],
    /// Rows whose quota details are open.
    open: [bool; 3],
    /// Where each row was last laid out.
    areas: [[i32; 4]; 3],
    /// The accessible name last given to each name button.
    spoken: [String; 3],
}

type Answer = (Row, Result<Reading, Failure>);

struct Stopped {
    op: u64,
    row: Row,
    targets: Vec<Instance>,
    outcomes: Vec<Outcome>,
}

struct Ui {
    hwnd: HWND,
    controls: Controls,
    rules: Rules,
    me: Me,
    prefs: Prefs,
    taskbar_created: u32,
    icon: HICON,
    fonts: Cell<Fonts>,
    glass: RefCell<Option<Glass>>,
    wall: RefCell<Wall>,
    dragged: Cell<Instant>,
    state: RefCell<State>,
    results: (Sender<Stopped>, Receiver<Stopped>),
    sources: Arc<Sources>,
    answers: (Sender<Answer>, Receiver<Answer>),
    names: AccNames,
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

pub fn run(app: &str, rules: Rules, sources: Sources) -> io::Result<()> {
    let class = wide(app);
    // SAFETY: the name is zero-terminated. Null means failure.
    let mutex = unsafe { CreateMutexW(null(), 0, wide(&format!("Local\\{app}")).as_ptr()) };
    let error = win::last_error();
    if mutex.is_null() && error != ERROR_ACCESS_DENIED {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    // SAFETY: a fresh handle that nothing else owns. Kept open for the life of the app.
    let _mutex = (!mutex.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(mutex) });
    if error == ERROR_ALREADY_EXISTS || mutex.is_null() {
        return show_existing(&class);
    }

    // SAFETY: window and control setup on the thread that will pump messages.
    unsafe {
        CoInitializeEx(null(), 2); // COINIT_APARTMENTTHREADED, only for accessible names
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        });
        let instance = GetModuleHandleW(null());
        let icon = make_icon(GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()));
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hIcon: icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(io::Error::last_os_error());
        }
        let prefs = Prefs::new(app);
        let topmost = prefs.get("Topmost").unwrap_or(1) != 0;
        let saved = prefs.get("X").zip(prefs.get("Y"));
        let start = saved.unwrap_or((0, 0));
        let hwnd = CreateWindowExW(
            // A tool window has no taskbar button.
            WS_EX_CONTROLPARENT | WS_EX_TOOLWINDOW | if topmost { WS_EX_TOPMOST } else { 0 },
            class.as_ptr(),
            wide("Rustery Monitor").as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN,
            start.0,
            start.1,
            WIDTH,
            220,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        // Lets Explorer and a normal second launch reach an elevated panel.
        for message in [taskbar_created, WM_SHOW_PANEL, WM_TRAY] {
            ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, null_mut());
        }
        let ui = Rc::new(Ui {
            hwnd,
            controls: Controls::create(hwnd, instance)?,
            rules,
            me: Me::current()?,
            prefs,
            taskbar_created,
            icon,
            fonts: Cell::new(Fonts::NONE),
            glass: RefCell::new(None),
            wall: RefCell::new(Wall {
                backdrop: Backdrop::solid(Palette::current().fallback),
                version: 0,
                seen: None,
                again: false,
                stale: false,
            }),
            dragged: Cell::new(Instant::now()),
            state: RefCell::new(State {
                anchor: start,
                ..State::default()
            }),
            results: channel(),
            sources: Arc::new(sources),
            answers: channel(),
            names: AccNames::new(),
        });
        UI.with(|slot| *slot.borrow_mut() = Some(ui.clone()));
        ui.start(saved.is_some());
        drop(ui);

        let mut msg = MSG::default();
        loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                0 => break,
                -1 => return Err(io::Error::last_os_error()),
                _ => {}
            }
            // Enter presses the focused button. Outside a dialog box nothing else maps it.
            if msg.message == WM_KEYDOWN
                && msg.wParam == VK_RETURN as usize
                && SendMessageW(msg.hwnd, WM_GETDLGCODE, 0, 0) & DLGC_BUTTON as isize != 0
            {
                PostMessageW(msg.hwnd, BM_CLICK, 0, 0);
                continue;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

/// Ask the panel that is already running to show itself.
fn show_existing(class: &[u16]) -> io::Result<()> {
    for _ in 0..20 {
        // SAFETY: plain window calls. A stale hwnd only makes the post fail.
        unsafe {
            let hwnd = FindWindowW(class.as_ptr(), null());
            if !hwnd.is_null() {
                AllowSetForegroundWindow(win::window_pid(hwnd));
                if PostMessageW(hwnd, WM_SHOW_PANEL, 0, 0) != 0 {
                    return Ok(());
                }
            }
        }
        // The first copy may still be creating its window.
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other(
        "another copy is running but did not answer",
    ))
}

impl Controls {
    fn create(parent: HWND, instance: HINSTANCE) -> io::Result<Self> {
        let make = |class: &str, text: &str, style: u32, id: usize| {
            // SAFETY: standard child controls owned by parent.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    wide(class).as_ptr(),
                    wide(text).as_ptr(),
                    WS_CHILD | style,
                    0,
                    0,
                    0,
                    0,
                    parent,
                    id as HMENU,
                    instance,
                    null(),
                )
            };
            if hwnd.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(hwnd)
        };
        let label = |text: &str, show: u32| make("STATIC", text, show | LABEL, 0);
        let button = |text: &str, id: usize, show: u32| make("BUTTON", text, show | WS_TABSTOP, id);
        // Tab goes in the order of creation: row by row, and the close button last.
        let row = |i: usize| -> io::Result<RowControls> {
            Ok(RowControls {
                name: button(ROWS[i].name(), ID_FRONT + i, WS_VISIBLE)?,
                groups: label("", 0)?,
                quota: button("", ID_QUOTA + i, WS_VISIBLE)?,
                note: label("", 0)?,
                detail: label("", 0)?,
                end: button("End task", ID_END + i, 0)?,
            })
        };
        Ok(Self {
            heads: [
                label("5h left", WS_VISIBLE)?,
                label("Week left", WS_VISIBLE)?,
            ],
            rows: [row(0)?, row(1)?, row(2)?],
            prompt: label("", 0)?,
            picks: [
                button("", ID_PICK_DESKTOP, 0)?,
                button("", ID_PICK_CLI, 0)?,
                button("", ID_PICK_BOTH, 0)?,
            ],
            cancel: button("Cancel", ID_CANCEL, 0)?,
            confirm: button("", ID_CONFIRM, 0)?,
            footer: label("", 0)?,
            close: button("Hide panel to tray", ID_CLOSE, WS_VISIBLE)?,
        })
    }

    fn all(&self) -> Vec<HWND> {
        let rows = self
            .rows
            .iter()
            .flat_map(|r| [r.name, r.groups, r.quota, r.note, r.detail, r.end]);
        rows.chain([self.prompt, self.footer, self.close])
            .chain(self.heads)
            .chain(self.picks)
            .chain([self.cancel, self.confirm])
            .collect()
    }
}

const PICKS: [&[Kind]; 3] = [
    &[Kind::ClaudeDesktop],
    &[Kind::ClaudeCli],
    &[Kind::ClaudeDesktop, Kind::ClaudeCli],
];

fn window_text(hwnd: HWND) -> Vec<u16> {
    let mut text = vec![0u16; 1024];
    // SAFETY: the length passed is the buffer's length.
    let len = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32) };
    text.truncate(len as usize);
    text
}

fn set_text(hwnd: HWND, text: &str) -> bool {
    if String::from_utf16_lossy(&window_text(hwnd)) == text {
        return false;
    }
    // SAFETY: the string outlives the call.
    unsafe { SetWindowTextW(hwnd, wide(text).as_ptr()) };
    true
}

fn set_shown(hwnd: HWND, show: bool) -> bool {
    // SAFETY: plain window calls on our own control.
    unsafe {
        let was = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
        if was != show {
            ShowWindow(hwnd, if show { SW_SHOWNA } else { SW_HIDE });
        }
        was != show
    }
}

fn index(row: Row) -> usize {
    row as usize
}

fn unix_now() -> i64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs() as i64)
}

impl Ui {
    fn start(&self, placed: bool) {
        // The half second before the panel appears counts from here, so the work below is in it.
        // SAFETY: a timer on our own window.
        unsafe { SetTimer(self.hwnd, TIMER_REVEAL, REVEAL_MS, None) };
        for (row, c) in ROWS.iter().zip(&self.controls.rows) {
            self.names.set(c.end, &format!("End task, {}", row.name()));
        }
        self.load_fonts();
        // Last run's figures show at once, and every lookup starts now.
        let saved = quota::recall(&self.sources.kept(), Instant::now(), unix_now());
        self.state.borrow_mut().quotas = saved;
        while self.ask_quota() {}
        self.ensure_tray();
        self.wall.borrow_mut().seen = glass::wallpaper_stamp();
        self.read_wallpaper();
        self.refresh();
        if !placed {
            // First use: bottom right of the work area.
            let (_, work) = self.work_area((0, 0), (1, 1));
            let size = self.plan().size;
            let margin = self.px(SIDE);
            self.state.borrow_mut().anchor = (work.2 - size.0 - margin, work.3 - size.1 - margin);
        }
        self.layout();
    }

    fn px(&self, value: i32) -> i32 {
        value * self.state.borrow().dpi / 96
    }

    fn scale(&self) -> f32 {
        self.state.borrow().dpi as f32 / 96.0
    }

    fn visible(&self) -> bool {
        // SAFETY: plain query on our own window.
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    fn load_fonts(&self) {
        // SAFETY: sized struct in, fonts owned by us, old ones freed after the controls let go.
        unsafe {
            let dpi = GetDpiForWindow(self.hwnd);
            self.state.borrow_mut().dpi = dpi as i32;
            let mut metrics = NONCLIENTMETRICSW {
                cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
                ..Default::default()
            };
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&raw mut metrics).cast(),
                0,
                dpi,
            );
            // Sizes follow the user's message font, which is 12 pixels at 96 DPI by default.
            let base = metrics.lfMessageFont.lfHeight.abs();
            let make = |face: &str, size: i32, weight: u32| {
                let mut font = metrics.lfMessageFont;
                font.lfHeight = -((size * base + 6) / 12);
                font.lfWidth = 0;
                font.lfWeight = weight as i32;
                font.lfFaceName = [0; 32];
                for (slot, unit) in font.lfFaceName.iter_mut().zip(face.encode_utf16()) {
                    *slot = unit;
                }
                CreateFontIndirectW(&font)
            };
            let text = "Segoe UI Variable Text";
            let next = Fonts {
                small: make(text, 11, FW_NORMAL),
                body: make(text, 12, FW_NORMAL),
                strong: make(text, 12, FW_SEMIBOLD),
                name: make(text, 14, FW_SEMIBOLD),
                figures: make("Segoe UI Variable Display", 19, FW_SEMIBOLD),
            };
            let old = self.fonts.replace(next);
            let c = &self.controls;
            for hwnd in c.all() {
                SendMessageW(hwnd, WM_SETFONT, next.small as usize, 0);
            }
            for hwnd in [c.prompt, c.cancel].into_iter().chain(c.picks) {
                SendMessageW(hwnd, WM_SETFONT, next.body as usize, 0);
            }
            SendMessageW(c.confirm, WM_SETFONT, next.strong as usize, 0);
            for row in &c.rows {
                SendMessageW(row.name, WM_SETFONT, next.name as usize, 0);
                SendMessageW(row.quota, WM_SETFONT, next.figures as usize, 0);
            }
            for font in [old.small, old.body, old.strong, old.name, old.figures] {
                DeleteObject(font);
            }
        }
        // The painted glass belongs to the old scale.
        drop(self.glass.take());
    }

    // ---- status -------------------------------------------------------------------------

    fn status(state: &State, row: Row) -> Status {
        if state.checked {
            Status::of(&state.scan, row)
        } else {
            Status::Checking
        }
    }

    fn refresh(&self) {
        self.drain_results();
        self.drain_answers();
        let scan = self.me.scan(&self.rules);
        let mut lost_focus = false;
        {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            state.scan = scan;
            state.checked = true;
            for row in ROWS {
                let status = Status::of(&state.scan, row);
                state.notes[index(row)].take_if(|note| note.1 != status);
            }
            if let Some(open) = state.confirm.take() {
                let next = open.reconcile(&state.scan);
                if next.is_none() {
                    let status = Status::of(&state.scan, open.row);
                    let what = model::describe(open.row, &open.targets);
                    state.notes[index(open.row)] = Some((format!("{what} closed."), status));
                }
                lost_focus = next.as_ref() != Some(&open);
                state.confirm = next;
            }
        }
        if !self.state.borrow().tray_ok {
            self.ensure_tray();
        }
        self.render();
        if lost_focus {
            self.focus_safe();
        }
    }

    /// Cancel while a choice is open, otherwise the first usable button.
    fn focus_safe(&self) {
        let open = self.state.borrow().confirm.is_some();
        // SAFETY: plain focus calls. Another app keeps its focus, and ours waits for activation.
        unsafe {
            if !open && IsWindowVisible(GetFocus()) != 0 {
                return;
            }
            let target = if open {
                self.controls.cancel
            } else {
                GetNextDlgTabItem(self.hwnd, null_mut(), 0)
            };
            if IsChild(self.hwnd, GetFocus()) != 0 {
                SetFocus(target);
            } else {
                self.state.borrow_mut().last_focus = Some(target);
            }
        }
    }

    // ---- quotas -------------------------------------------------------------------------

    /// Start the most overdue lookup, if one is due. Returns whether it did.
    fn ask_quota(&self) -> bool {
        let now = Instant::now();
        let row = {
            let mut state = self.state.borrow_mut();
            let late = |row: &Row| state.quotas[index(*row)].overdue(now);
            let due = ROWS.into_iter().filter(|row| late(row).is_some());
            // The first of equals, so rows start in display order.
            let Some(row) = due.rev().max_by_key(|row| late(row)) else {
                return false;
            };
            state.quotas[index(row)].begin(row, now);
            row
        };
        let (sources, sender) = (self.sources.clone(), self.answers.0.clone());
        let hwnd = self.hwnd as isize;
        let worker = std::thread::Builder::new().spawn(move || {
            if sender.send((row, sources.read(row))).is_ok() {
                // If this wakeup fails, the next refresh collects the answer.
                // SAFETY: a stale hwnd only makes the post fail.
                unsafe { PostMessageW(hwnd as HWND, WM_QUOTA, 0, 0) };
            }
        });
        if let Err(error) = worker {
            let failure = Failure::unavailable(format!("The lookup could not start. {error}"));
            let mut state = self.state.borrow_mut();
            state.quotas[index(row)].finish(row, now, Err(failure));
        }
        true
    }

    /// Take in finished lookups, and save what they leave for the next launch.
    fn drain_answers(&self) {
        let saved = {
            let mut state = self.state.borrow_mut();
            let mut any = false;
            for (row, answer) in self.answers.1.try_iter() {
                state.quotas[index(row)].finish(row, Instant::now(), answer);
                any = true;
            }
            any.then(|| quota::keep(&state.quotas, Instant::now(), unix_now()))
        };
        if let Some(saved) = saved {
            // Without it the next launch only starts empty, so a failure needs no message.
            let _ = self.sources.keep(&saved);
        }
    }

    fn toggle_details(&self, row: Row) {
        {
            let mut state = self.state.borrow_mut();
            let open = &mut state.open[index(row)];
            *open = !*open;
        }
        self.render();
    }

    /// Why the figures are dimmed, when that is worth a line. A refresh already on its way is
    /// not, so a launch or a return from the tray does not make the panel jump.
    fn caption(track: &Track, row: Row) -> String {
        let now = Instant::now();
        if track.failure.is_none() && track.pending(now) {
            return String::new();
        }
        track.doubt(row, now, unix_now())
    }

    fn group_names(&self, row: Row) -> Vec<&'static str> {
        let state = self.state.borrow();
        let reading = state.quotas[index(row)].reading.as_ref();
        let groups = reading.into_iter().flat_map(|r| &r.groups);
        groups.map(|g| g.name).filter(|n| !n.is_empty()).collect()
    }

    fn reset_lines(&self, row: Row) -> Vec<ResetLine> {
        let today = unix_now();
        let resets = self.state.borrow().quotas[index(row)].resets();
        let cell = |at: Option<i64>| match at {
            None => ("–".to_string(), String::new()),
            Some(at) if at <= today => ("due".to_string(), String::new()),
            Some(at) => match win::local_parts(at, today) {
                None => ("?".to_string(), String::new()),
                Some((clock, day)) => (clock, day.map(|[short, _]| short).unwrap_or_default()),
            },
        };
        resets
            .into_iter()
            .map(|(name, times)| (name, times.map(cell)))
            .collect()
    }

    fn note(&self, row: Row, text: String) {
        let mut state = self.state.borrow_mut();
        let status = Self::status(&state, row);
        state.notes[index(row)] = (!text.is_empty()).then_some((text, status));
    }

    /// The words under a row. Running and closed are left to the dot.
    fn row_words(state: &State, row: Row) -> String {
        let i = index(row);
        let status = Self::status(state, row);
        let first = if state.ending[i].is_some() {
            "Ending…".into()
        } else if let Some((text, _)) = &state.notes[i] {
            text.clone()
        } else {
            match status {
                Status::Checking => status.text(row),
                Status::Unknown => format!("{}. {}", status.text(row), status.detail()),
                _ => status.detail().into(),
            }
        };
        let doubt = Self::caption(&state.quotas[i], row);
        let words = [first, doubt];
        words
            .iter()
            .filter(|w| !w.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Bring the controls in line with the state. Touches only what changed.
    fn render(&self) {
        let groups = ROWS.map(|row| self.group_names(row).join("\n"));
        let state = self.state.borrow();
        let mut texts = Vec::new();
        let mut shown = Vec::new();
        let mut enabled = Vec::new();
        let mut spoken = Vec::new();
        for ((row, c), groups) in ROWS.iter().zip(&self.controls.rows).zip(groups) {
            let i = index(*row);
            let status = Self::status(&state, *row);
            let ending = state.ending[i].is_some();
            let words = Self::row_words(&state, *row);
            shown.push((c.note, !words.is_empty()));
            texts.push((c.note, words));
            shown.push((c.groups, !groups.is_empty()));
            texts.push((c.groups, groups));
            shown.push((c.end, status.running() && !ending));
            let desktop = state.checked && state.scan.count(row.desktop()) > 0;
            enabled.push((c.name, desktop));
            let front = if desktop { ". Bring to front" } else { "" };
            let name = format!("{}, {}{front}", row.name(), status.text(*row));
            if state.spoken[i] != name {
                spoken.push((i, c.name, name));
            }
            let (now, today) = (Instant::now(), unix_now());
            let track = &state.quotas[i];
            let open = state.open[i];
            let said = track.spoken(*row, now, today);
            let action = if open { "Hide details" } else { "Show details" };
            texts.push((c.quota, format!("{said}{action}")));
            shown.push((c.detail, open));
            if open {
                let when = |at| win::local_time(at, today);
                texts.push((c.detail, track.details(*row, now, today, when)));
            }
        }
        let c = &self.controls;
        let confirm = state.confirm.clone();
        let picking = confirm.as_ref().is_some_and(|f| f.kinds.is_empty());
        shown.push((c.prompt, confirm.is_some()));
        shown.push((c.cancel, confirm.is_some()));
        shown.push((c.confirm, confirm.is_some() && !picking));
        for (hwnd, kinds) in c.picks.iter().zip(PICKS) {
            shown.push((*hwnd, picking));
            if let Some(f) = &confirm {
                texts.push((*hwnd, f.choice_label(kinds)));
            }
        }
        if let Some(f) = &confirm {
            texts.push((c.prompt, f.prompt()));
            texts.push((c.confirm, model::confirm_label(f.row, &f.targets)));
        }
        let mut footer = state.footer.clone();
        if !state.tray_ok && footer.is_empty() {
            footer = "The tray icon is unavailable, so this panel stays open.".into();
        }
        shown.push((c.footer, !footer.is_empty()));
        texts.push((c.footer, footer));
        drop(state);

        let mut changed = false;
        for (hwnd, text) in texts {
            changed |= set_text(hwnd, &text);
        }
        for (i, hwnd, name) in spoken {
            self.names.set(hwnd, &name);
            self.state.borrow_mut().spoken[i] = name;
            // The dot and the tag are drawn from the same facts.
            changed = true;
        }
        // SAFETY: plain calls on our own controls.
        unsafe {
            for (hwnd, on) in enabled {
                if (IsWindowEnabled(hwnd) != 0) != on {
                    // Never strand keyboard focus on a disabled button.
                    if !on && GetFocus() == hwnd {
                        SetFocus(GetNextDlgTabItem(self.hwnd, hwnd, 0));
                    }
                    EnableWindow(hwnd, on as i32);
                    changed = true;
                }
            }
            if let Some(f) = &confirm {
                let keep = format!("Cancel, leave {} running", f.row.name());
                self.names.set(c.cancel, &keep);
                // Tab goes from the row that opened the choice straight into it.
                let mut after = c.rows[index(f.row)].end;
                for hwnd in [c.picks[0], c.picks[1], c.picks[2], c.cancel, c.confirm] {
                    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                    SetWindowPos(hwnd, after, 0, 0, 0, 0, flags);
                    after = hwnd;
                }
            }
        }
        for (hwnd, on) in shown {
            // SAFETY: plain focus calls on our own controls.
            unsafe {
                // Nor on a hidden one.
                if !on && GetFocus() == hwnd {
                    SetFocus(GetNextDlgTabItem(self.hwnd, hwnd, 0));
                }
            }
            changed |= set_shown(hwnd, on);
        }
        if changed || self.glass.borrow().is_none() {
            self.layout();
        }
    }

    // ---- layout -------------------------------------------------------------------------

    fn columns(&self) -> Columns {
        let right = WIDTH - LEFT;
        let action = right - BUTTON_H;
        let week = (action - GAP - WEEK_W, action - GAP);
        let five = (week.0 - GAP - FIVE_W, week.0 - GAP);
        let group = (five.0 - GAP - GROUP_W, five.0 - GAP);
        let both = |(a, b): (i32, i32)| (self.px(a), self.px(b));
        Columns {
            group: both(group),
            five: both(five),
            week: both(week),
            action: self.px(action),
            right: self.px(right),
        }
    }

    /// The size a text needs in a font, wrapped to a width.
    fn text_size(&self, text: &[u16], font: HFONT, width: i32) -> (i32, i32) {
        let mut text = text.to_vec();
        let len = text.len() as i32;
        let mut rect = RECT {
            right: width,
            ..Default::default()
        };
        // SAFETY: the DC is released, and the font is restored before that.
        unsafe {
            let dc = GetDC(self.hwnd);
            let old = SelectObject(dc, font);
            let flags = DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX;
            DrawTextW(dc, text.as_mut_ptr(), len, &mut rect, flags);
            SelectObject(dc, old);
            ReleaseDC(self.hwnd, dc);
        }
        (rect.right, rect.bottom)
    }

    fn measure(&self, hwnd: HWND, width: i32) -> (i32, i32) {
        // SAFETY: plain message to our own control.
        let font = unsafe { SendMessageW(hwnd, WM_GETFONT, 0, 0) } as HFONT;
        self.text_size(&window_text(hwnd), font, width)
    }

    /// The extra word beside Claude's name when Claude Code is running.
    fn tag(&self, row: Row) -> String {
        match Self::status(&self.state.borrow(), row) {
            Status::Running { cli, .. } if cli > 0 => format!("{cli} CLI"),
            _ => String::new(),
        }
    }

    fn footnote(&self, row: Row) -> Vec<u16> {
        let state = self.state.borrow();
        let note = state.quotas[index(row)].footnote(row, Instant::now());
        note.encode_utf16().collect()
    }

    /// A line of reset times is taller when a weekday goes under a clock.
    fn line_height(&self, line: &ResetLine) -> i32 {
        let days = line.1.iter().any(|(_, day)| !day.is_empty());
        self.px(SMALL_H) * if days { 2 } else { 1 }
    }

    fn detail_height(&self, row: Row) -> i32 {
        let lines = self.reset_lines(row);
        let table: i32 = lines.iter().map(|line| self.line_height(line)).sum();
        let gap = if lines.is_empty() { 0 } else { self.px(3) };
        let width = self.columns().right - self.px(TEXT);
        let note = self.text_size(&self.footnote(row), self.fonts.get().small, width);
        table + gap + note.1
    }

    fn plan(&self) -> Plan {
        let px = |v| self.px(v);
        let c = &self.controls;
        let col = self.columns();
        let width = px(WIDTH);
        let button_h = px(BUTTON_H);
        let mut places = Vec::new();
        let mut place = |hwnd, x: i32, y: i32, w: i32, h: i32| {
            let rect = RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            };
            places.push((hwnd, rect));
        };
        let shown = |hwnd| {
            // SAFETY: plain query on our own control.
            unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0 }
        };
        let (confirm, open) = {
            let state = self.state.borrow();
            (state.confirm.as_ref().map(|f| f.row), state.open)
        };

        let mut y = px(TOP);
        for (hwnd, (left, right)) in c.heads.into_iter().zip([col.five, col.week]) {
            place(hwnd, left, y, right - left, px(HEAD_H));
        }
        let close = px(CLOSE_W);
        let inset = (button_h - close) / 2;
        place(c.close, col.action + inset, y + inset, close, close);
        y += px(HEAD_H);

        let mut raised = Vec::new();
        let mut areas = [[0; 4]; 3];
        for (row, r) in ROWS.iter().zip(&c.rows) {
            let i = index(*row);
            if i > 0 {
                y += px(ROW_GAP);
            }
            let top = y;
            y += px(ROW_PAD);
            let lines = self.group_names(*row).len() as i32;
            let main = (lines * px(LINE_H)).max(button_h);
            let middle = y + (main - button_h) / 2;
            let name_right = if lines > 0 {
                col.group.0 - px(GAP)
            } else {
                col.group.1
            };
            let tag: Vec<u16> = self.tag(*row).encode_utf16().collect();
            let tag_w = if tag.is_empty() {
                0
            } else {
                self.text_size(&tag, self.fonts.get().small, width).0 + px(6)
            };
            let name_x = px(LEFT - 4);
            let name_w = px(4 + DOT + GAP + 8) + self.measure(r.name, width).0 + tag_w;
            place(
                r.name,
                name_x,
                middle,
                name_w.min(name_right - name_x),
                button_h,
            );
            if lines > 0 {
                let tall = lines * px(LINE_H);
                place(
                    r.groups,
                    col.group.0,
                    y + (main - tall) / 2,
                    px(GROUP_W),
                    tall,
                );
            }
            let quota_x = col.five.0 - px(4);
            let quota_w = col.week.1 + px(4) - quota_x;
            place(r.quota, quota_x, y - px(2), quota_w, main + px(4));
            place(r.end, col.action, middle, button_h, button_h);
            y += main;
            if shown(r.note) {
                let wide = col.week.1 + px(4) - px(TEXT);
                let h = self.measure(r.note, wide).1;
                place(r.note, px(TEXT), y + px(2), wide, h);
                y += px(2) + h;
            }
            if shown(r.detail) {
                let h = self.detail_height(*row);
                place(r.detail, px(LEFT), y + px(6), col.right - px(LEFT), h);
                y += px(6) + h;
            }
            if confirm == Some(*row) {
                let wide = col.right - px(TEXT);
                let h = self.measure(c.prompt, wide).1;
                place(c.prompt, px(TEXT), y + px(10), wide, h);
                y += px(10) + h + px(9);
                // The buttons sit against the right edge, on as many lines as they need.
                let buttons = [c.picks[0], c.picks[1], c.picks[2], c.cancel, c.confirm];
                let mut rows: Vec<(Vec<(HWND, i32)>, i32)> = vec![(Vec::new(), 0)];
                for hwnd in buttons.into_iter().filter(|b| shown(*b)) {
                    let w = self.measure(hwnd, width).0 + px(28);
                    let used = rows.last().map_or(0, |line| line.1);
                    if used > 0 && used + px(6) + w > wide {
                        rows.push((Vec::new(), 0));
                    }
                    if let Some((line, used)) = rows.last_mut() {
                        *used += w + if line.is_empty() { 0 } else { px(6) };
                        line.push((hwnd, w));
                    }
                }
                for (n, (line, used)) in rows.into_iter().enumerate() {
                    if n > 0 {
                        y += px(6);
                    }
                    let mut x = col.right - used;
                    for (hwnd, w) in line {
                        place(hwnd, x, y, w, button_h);
                        x += w + px(6);
                    }
                    y += button_h;
                }
                y += px(2);
            }
            y += px(ROW_PAD);
            areas[i] = [px(SIDE), top, width - px(SIDE), y];
            if open[i] || confirm == Some(*row) {
                raised.push(areas[i]);
            }
        }
        if shown(c.footer) {
            let wide = col.right - px(LEFT);
            let h = self.measure(c.footer, wide).1;
            place(c.footer, px(LEFT), y + px(6), wide, h);
            y += px(6) + h;
        }
        y += px(BOTTOM);
        Plan {
            places,
            size: (width, y),
            raised,
            areas,
        }
    }

    /// The monitor nearest to a position, and its work area.
    fn work_area(&self, pos: (i32, i32), size: (i32, i32)) -> (HMONITOR, (i32, i32, i32, i32)) {
        let rect = RECT {
            left: pos.0,
            top: pos.1,
            right: pos.0 + size.0,
            bottom: pos.1 + size.1,
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: nearest never returns null, and info is sized.
        unsafe {
            let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, &mut info);
            let w = info.rcWork;
            (monitor, (w.left, w.top, w.right, w.bottom))
        }
    }

    fn position(&self) -> (i32, i32) {
        let mut rect = RECT::default();
        // SAFETY: valid output.
        unsafe { GetWindowRect(self.hwnd, &mut rect) };
        (rect.left, rect.top)
    }

    fn layout(&self) {
        let plan = self.plan();
        let size = plan.size;
        let (anchor, moving) = {
            let mut state = self.state.borrow_mut();
            state.areas = plan.areas;
            (state.anchor, state.moving)
        };
        let (_, work) = self.work_area(anchor, size);
        let pos = if moving {
            self.position()
        } else {
            model::clamp(anchor, size, work)
        };
        self.make_glass(pos, size, plan.raised);
        // SAFETY: plain calls on our own windows.
        unsafe {
            let hold = if moving { SWP_NOMOVE } else { 0 };
            let flags = SWP_NOZORDER | SWP_NOACTIVATE | hold;
            SetWindowPos(self.hwnd, null_mut(), pos.0, pos.1, size.0, size.1, flags);
            for (hwnd, r) in plan.places {
                // Reused pixels would keep text that was clipped at its old place.
                let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS;
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                SetWindowPos(hwnd, null_mut(), r.left, r.top, w, h, flags);
            }
            let all = RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN;
            RedrawWindow(self.hwnd, null(), null_mut(), all);
        }
    }

    /// Paint the surface everything else sits on, if anything it shows has changed.
    fn make_glass(&self, at: (i32, i32), size: (i32, i32), raised: Vec<[i32; 4]>) -> bool {
        let painted = Painted {
            at,
            size,
            raised,
            palette: Palette::current(),
            wallpaper: self.wall.borrow().version,
            dpi: self.state.borrow().dpi,
        };
        let restyle = {
            let known = self.glass.borrow();
            if known.as_ref().is_some_and(|g| g.painted == painted) {
                return false;
            }
            let same = |g: &Glass| g.painted.palette == painted.palette;
            !known.as_ref().is_some_and(same)
        };
        let Some(mut canvas) = Canvas::new(size.0, size.1) else {
            return false;
        };
        let palette = painted.palette;
        let scale = self.scale();
        canvas.glass(&palette, &self.wall.borrow().backdrop, at, scale);
        for row in &painted.raised {
            let area: Area = row.map(|v| v as f32);
            let radius = ROW_RADIUS as f32 * scale;
            canvas.round(palette.raised, area, radius, None);
            let [(light, _), ..] = palette.rim;
            let lit = (light, palette.raised.1 * 1.8);
            let none = (light, 0.0);
            canvas.rim([lit, none, none], area, radius, scale);
        }
        if restyle {
            let round = DWMWCP_ROUND;
            let dark = palette.dark as i32;
            // The glass paints its own lit edge. High Contrast keeps a plain one.
            let edge = if palette.plain {
                glass::swap(palette.edge)
            } else {
                DWMWA_COLOR_NONE
            };
            let set = |what: i32, value: *const c_void| {
                // SAFETY: each attribute is four bytes.
                unsafe { DwmSetWindowAttribute(self.hwnd, what as u32, value, 4) };
            };
            set(DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const round).cast());
            set(DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const dark).cast());
            set(DWMWA_BORDER_COLOR, (&raw const edge).cast());
        }
        // SAFETY: the pattern brush keeps its own copy of the pixels.
        let brush = unsafe { CreatePatternBrush(canvas.bitmap) };
        let next = Glass {
            canvas,
            brush,
            painted,
        };
        drop(self.glass.replace(Some(next)));
        true
    }

    /// Let the glass follow the panel while it is dragged.
    fn follow(&self) {
        if self.dragged.get().elapsed() < DRAG_FRAME {
            return;
        }
        self.dragged.set(Instant::now());
        let known = self.glass.borrow().as_ref().map(|g| g.painted.clone());
        let Some(known) = known else {
            return;
        };
        if self.make_glass(self.position(), known.size, known.raised) {
            let all = RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW;
            // SAFETY: plain call on our own window.
            unsafe { RedrawWindow(self.hwnd, null(), null_mut(), all) };
        }
    }

    // ---- wallpaper ----------------------------------------------------------------------

    /// Ask Windows for the wallpaper as it is now. Returns whether it differs.
    fn read_wallpaper(&self) -> bool {
        let fallback = || Backdrop::solid(Palette::current().fallback);
        let backdrop = Backdrop::capture().unwrap_or_else(fallback);
        let mut wall = self.wall.borrow_mut();
        wall.stale = false;
        if wall.backdrop == backdrop {
            return false;
        }
        wall.backdrop = backdrop;
        wall.version += 1;
        true
    }

    /// A slideshow may change the wallpaper without a word, so look at its file's time.
    fn watch_wallpaper(&self) {
        let stamp = glass::wallpaper_stamp();
        let due = {
            let mut wall = self.wall.borrow_mut();
            let changed = wall.seen != stamp;
            wall.seen = stamp;
            let due = changed || wall.again || wall.stale;
            wall.again = changed;
            due
        };
        if due && self.read_wallpaper() {
            self.layout();
        }
    }

    /// Windows says something about the desktop changed.
    fn wallpaper_may_have_changed(&self) {
        // SAFETY: a timer on our own window. Setting it again only moves it back.
        unsafe { SetTimer(self.hwnd, TIMER_WALL, WALL_SETTLE_MS, None) };
    }

    fn wallpaper_settled(&self) {
        // SAFETY: plain call on our own timer.
        unsafe { KillTimer(self.hwnd, TIMER_WALL) };
        if !self.visible() {
            // Hidden costs nothing. It is read when the panel returns.
            self.wall.borrow_mut().stale = true;
        } else if self.read_wallpaper() {
            self.layout();
        }
    }

    // ---- drawing ------------------------------------------------------------------------

    fn paint(&self) {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: Begin and End are paired.
        let dc = unsafe { BeginPaint(self.hwnd, &mut ps) };
        if let Some(glass) = &*self.glass.borrow() {
            glass.canvas.show(dc, 0, 0);
        }
        // SAFETY: as above.
        unsafe { EndPaint(self.hwnd, &ps) };
    }

    /// A canvas holding the glass behind a control.
    fn under(&self, hwnd: HWND, w: i32, h: i32) -> Option<(Canvas, Palette)> {
        let glass = self.glass.borrow();
        let glass = glass.as_ref()?;
        let mut canvas = Canvas::new(w, h)?;
        let at = self.child_rect(hwnd);
        canvas.copy(&glass.canvas, at.left, at.top);
        Some((canvas, glass.painted.palette))
    }

    /// Native buttons keep their behaviour and only have their look replaced.
    fn draw_button(&self, draw: &NMCUSTOMDRAW) -> LRESULT {
        if draw.dwDrawStage != CDDS_PREPAINT {
            return CDRF_DODEFAULT as LRESULT;
        }
        let hwnd = draw.hdr.hwndFrom;
        let (w, h) = (draw.rc.right - draw.rc.left, draw.rc.bottom - draw.rc.top);
        let Some((mut canvas, p)) = self.under(hwnd, w, h) else {
            return CDRF_DODEFAULT as LRESULT;
        };
        let has = |flag: u32| draw.uItemState & flag != 0;
        let (hot, down) = (has(CDIS_HOT), has(CDIS_SELECTED));
        let unit = self.scale();
        let whole = canvas.inset(0.0);
        let c = &self.controls;
        let row = |pick: fn(&RowControls) -> HWND| c.rows.iter().position(|r| pick(r) == hwnd);
        let (name, quota, end) = (row(|r| r.name), row(|r| r.quota), row(|r| r.end));
        let close = c.close == hwnd;
        // These have no face until they are pointed at.
        let bare = name.is_some() || quota.is_some() || close;
        let strong = c.confirm == hwnd;
        // Round buttons and capsules are half as round as they are tall.
        let radius = if name.is_some() || quota.is_some() {
            5.0 * unit
        } else {
            h as f32 / 2.0
        };

        if strong {
            let fill = (p.danger, if down { 0.82 } else { 1.0 });
            canvas.round(fill, whole, radius, None);
        } else {
            let face = match (down, hot) {
                (true, _) => Some(p.press),
                (_, true) if end.is_some() => Some(p.warn),
                (_, true) if bare => Some(p.wash),
                (_, true) => Some(p.hover),
                _ if bare => None,
                _ => Some(p.face),
            };
            if let Some(face) = face {
                canvas.round(face, whole, radius, None);
            }
            if !bare {
                canvas.rim(p.rim, whole, radius, unit);
            }
        }
        // The outline is for the keyboard. Windows turns the cues on at the first Tab.
        if has(CDIS_FOCUS) && has(CDIS_SHOWKEYBOARDCUES) {
            canvas.round((p.accent, 1.0), whole, radius, Some(2.0 * unit));
            // Stays visible on a filled button.
            if strong {
                let inner = canvas.inset(2.0 * unit);
                canvas.round((p.on_danger, 1.0), inner, radius - 2.0 * unit, Some(unit));
            }
        }
        let (x, y) = (w as f32 / 2.0, h as f32 / 2.0);
        if let Some(i) = name {
            self.draw_name(&mut canvas, &p, ROWS[i]);
        } else if let Some(i) = quota {
            self.draw_quota(&canvas, &p, ROWS[i]);
        } else if end.is_some() {
            let ink = if hot && !p.plain { p.danger } else { p.button };
            let half = 4.0 * unit;
            let square = [x - half, y - half, x + half, y + half];
            canvas.round((ink, 1.0), square, 2.0 * unit, None);
        } else if close {
            let ink = if hot { p.text } else { p.quiet };
            let (arm, width) = (3.2 * unit, 1.2 * unit);
            for side in [-1.0, 1.0] {
                let (from, to) = ((x - arm, y - arm * side), (x + arm, y + arm * side));
                canvas.stroke((ink, 1.0), from, to, width);
            }
        } else {
            // SAFETY: plain message to a live control.
            let font = unsafe { SendMessageW(hwnd, WM_GETFONT, 0, 0) } as HFONT;
            let ink = if strong { p.on_danger } else { p.button };
            let mut rect = draw.rc;
            let center = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
            draw_text(&canvas, &window_text(hwnd), &mut rect, font, ink, center);
        }
        canvas.show(draw.hdc, draw.rc.left, draw.rc.top);
        CDRF_SKIPDEFAULT as LRESULT
    }

    /// The dot that says whether it runs, the name, and Claude's session tag.
    fn draw_name(&self, canvas: &mut Canvas, p: &Palette, row: Row) {
        let status = Self::status(&self.state.borrow(), row);
        let px = |v| self.px(v);
        let size = DOT as f32 * self.scale();
        let (x, y) = (px(4) as f32 + size / 2.0, canvas.h as f32 / 2.0);
        canvas.mark(p, status, x, y, size);
        let fonts = self.fonts.get();
        let ink = if status == Status::Closed {
            p.quiet
        } else {
            p.text
        };
        let name: Vec<u16> = row.name().encode_utf16().collect();
        let left = px(4 + DOT + GAP);
        let mut rect = RECT {
            left,
            right: canvas.w,
            bottom: canvas.h,
            ..Default::default()
        };
        let line = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
        draw_text(canvas, &name, &mut rect, fonts.name, ink, line);
        let tag: Vec<u16> = self.tag(row).encode_utf16().collect();
        if !tag.is_empty() {
            rect.left = left + self.text_size(&name, fonts.name, px(WIDTH)).0 + px(6);
            rect.top = px(1);
            draw_text(canvas, &tag, &mut rect, fonts.small, p.quiet, line);
        }
    }

    /// The figures in their two columns, one line for each group.
    fn draw_quota(&self, canvas: &Canvas, p: &Palette, row: Row) {
        let col = self.columns();
        let left = col.five.0 - self.px(4);
        let line = self.px(LINE_H);
        let fonts = self.fonts.get();
        let state = self.state.borrow();
        let track = &state.quotas[index(row)];
        let put = |text: &str, edges: (i32, i32), top: i32, tall: i32, font, ink| {
            let text: Vec<u16> = text.encode_utf16().collect();
            let mut rect = RECT {
                left: edges.0 - left,
                top,
                right: edges.1 - left,
                bottom: top + tall,
            };
            let flags = DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
            draw_text(canvas, &text, &mut rect, font, ink, flags);
        };
        if let Some(message) = track.message() {
            let both = (col.five.0, col.week.1);
            put(message, both, 0, canvas.h, fonts.small, p.quiet);
        }
        let ink = if track.doubt(row, Instant::now(), unix_now()).is_empty() {
            p.text
        } else {
            p.faded
        };
        let groups = track.reading.as_ref().map_or(&[][..], |r| &r.groups);
        let first = (canvas.h - groups.len() as i32 * line) / 2;
        for (i, group) in groups.iter().enumerate() {
            let top = first + i as i32 * line;
            for (edges, window) in [(col.five, group.five), (col.week, group.week)] {
                let figure = quota::percent(window);
                put(&figure, edges, top, line, fonts.figures, ink);
            }
        }
    }

    /// Labels are drawn whole in one copy, so they never flash while the glass moves.
    fn draw_label(&self, draw: &DRAWITEMSTRUCT) {
        let hwnd = draw.hwndItem;
        let rect = draw.rcItem;
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let Some((canvas, p)) = self.under(hwnd, w, h) else {
            return;
        };
        let c = &self.controls;
        // SAFETY: plain message to a live control.
        let font = unsafe { SendMessageW(hwnd, WM_GETFONT, 0, 0) } as HFONT;
        let mut all = RECT {
            right: w,
            bottom: h,
            ..Default::default()
        };
        let right = DT_RIGHT | DT_VCENTER | DT_SINGLELINE;
        if c.heads.contains(&hwnd) {
            draw_text(&canvas, &window_text(hwnd), &mut all, font, p.quiet, right);
        } else if c.rows.iter().any(|r| r.groups == hwnd) {
            let text = String::from_utf16_lossy(&window_text(hwnd));
            let tall = self.px(LINE_H);
            for (i, name) in text.lines().enumerate() {
                let name: Vec<u16> = name.encode_utf16().collect();
                let top = i as i32 * tall;
                let mut line = RECT {
                    top,
                    bottom: top + tall,
                    ..all
                };
                draw_text(&canvas, &name, &mut line, font, p.quiet, right);
            }
        } else if let Some(i) = c.rows.iter().position(|r| r.detail == hwnd) {
            self.draw_detail(&canvas, &p, ROWS[i]);
        } else {
            let ink = if c.prompt == hwnd { p.text } else { p.quiet };
            let wrap = DT_LEFT | DT_WORDBREAK;
            draw_text(&canvas, &window_text(hwnd), &mut all, font, ink, wrap);
        }
        canvas.show(draw.hDC, rect.left, rect.top);
    }

    /// Reset times under their columns, then where the figures came from.
    fn draw_detail(&self, canvas: &Canvas, p: &Palette, row: Row) {
        let col = self.columns();
        let left = self.px(LEFT);
        let gap = self.px(GAP);
        let small = self.fonts.get().small;
        let tall = self.px(SMALL_H);
        let put = |text: &str, edges: (i32, i32), top: i32, ink: u32| {
            let text: Vec<u16> = text.encode_utf16().collect();
            let mut rect = RECT {
                left: edges.0 - left,
                top,
                right: edges.1 - left,
                bottom: top + tall,
            };
            draw_text(
                canvas,
                &text,
                &mut rect,
                small,
                ink,
                DT_RIGHT | DT_SINGLELINE,
            );
        };
        let lines = self.reset_lines(row);
        let mut top = 0;
        for (i, line) in lines.iter().enumerate() {
            let (group, cells) = line;
            if group.is_empty() {
                put("Resets", col.group, top, p.quiet);
            } else {
                if i == 0 {
                    // Under the name, where the group's own column is taken.
                    let mut rect = RECT {
                        left: self.px(TEXT) - left,
                        top,
                        right: col.group.0 - left,
                        bottom: top + tall,
                    };
                    let word: Vec<u16> = "Resets".encode_utf16().collect();
                    draw_text(canvas, &word, &mut rect, small, p.quiet, DT_SINGLELINE);
                }
                put(group, col.group, top, p.quiet);
            }
            for (edges, (clock, day)) in [col.five, col.week].into_iter().zip(cells) {
                // A long clock may reach into the gap on its left.
                let edges = (edges.0 - gap, edges.1);
                put(clock, edges, top, p.text);
                if !day.is_empty() {
                    put(day, edges, top + tall, p.quiet);
                }
            }
            top += self.line_height(line);
        }
        if !lines.is_empty() {
            top += self.px(3);
        }
        let mut rect = RECT {
            left: self.px(TEXT) - left,
            top,
            right: canvas.w,
            bottom: canvas.h,
        };
        let wrap = DT_LEFT | DT_WORDBREAK;
        draw_text(canvas, &self.footnote(row), &mut rect, small, p.quiet, wrap);
    }

    fn child_rect(&self, child: HWND) -> RECT {
        let mut rect = RECT::default();
        // SAFETY: RECT is laid out as the two POINTs being mapped.
        unsafe {
            GetWindowRect(child, &mut rect);
            MapWindowPoints(null_mut(), self.hwnd, (&raw mut rect).cast(), 2);
        }
        rect
    }

    /// Controls erase themselves with their own piece of the glass.
    fn label_brush(&self, dc: HDC, hwnd: HWND) -> Option<LRESULT> {
        let glass = self.glass.borrow();
        let glass = glass.as_ref()?;
        let at = self.child_rect(hwnd);
        // SAFETY: the DC is the one Windows handed us, and the brush outlives the painting.
        unsafe {
            SetBrushOrgEx(dc, -at.left, -at.top, null_mut());
            SetBkMode(dc, TRANSPARENT as i32);
        }
        Some(glass.brush as LRESULT)
    }

    // ---- show, hide, tray ---------------------------------------------------------------

    fn show(&self) {
        // SAFETY: plain call on our own timer.
        unsafe { KillTimer(self.hwnd, TIMER_REVEAL) };
        self.ask_quota();
        self.watch_wallpaper();
        self.refresh();
        self.layout();
        // SAFETY: plain calls on our own window.
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(self.hwnd);
            SetCoalescableTimer(self.hwnd, TIMER_REFRESH, REFRESH_MS, None, REFRESH_SLACK_MS);
        }
    }

    fn hide(&self) {
        if !self.ensure_tray() {
            self.render();
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.confirm = None;
            state.footer.clear();
            state.notes = Default::default();
        }
        // SAFETY: plain calls on our own window.
        unsafe {
            KillTimer(self.hwnd, TIMER_REFRESH);
            KillTimer(self.hwnd, TIMER_REVEAL);
            ShowWindow(self.hwnd, SW_HIDE);
        }
        self.render();
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        for (slot, unit) in data.szTip.iter_mut().zip(wide("Rustery Monitor")) {
            *slot = unit;
        }
        data
    }

    /// Make sure the icon is really there, adding it if not. Returns whether it is.
    fn ensure_tray(&self) -> bool {
        let mut data = self.tray_data();
        // SAFETY: a sized struct whose window and icon outlive the tray icon.
        let ok = unsafe {
            if Shell_NotifyIconW(NIM_MODIFY, &data) != 0 {
                true
            } else if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &data);
                true
            } else {
                false
            }
        };
        self.state.borrow_mut().tray_ok = ok;
        ok
    }

    fn tray_message(&self, lparam: LPARAM, wparam: WPARAM) {
        const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
        match lparam as u32 & 0xFFFF {
            NIN_SELECT | NIN_KEYSELECT => self.toggle(),
            WM_CONTEXTMENU => {
                let x = (wparam & 0xFFFF) as i16 as i32;
                let y = (wparam >> 16 & 0xFFFF) as i16 as i32;
                self.tray_menu(x, y);
            }
            _ => {}
        }
    }

    fn toggle(&self) {
        if self.visible() {
            self.hide();
        } else {
            self.show();
        }
    }

    fn topmost(&self) -> bool {
        // SAFETY: plain query on our own window.
        unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0 }
    }

    /// A popup menu of (id, text, checked, enabled). Returns the chosen id, or 0.
    fn menu(&self, items: &[(usize, &str, bool, bool)], x: i32, y: i32, flags: u32) -> usize {
        // SAFETY: the menu is destroyed before returning. No state borrow is held.
        unsafe {
            let menu = CreatePopupMenu();
            for (id, text, checked, enabled) in items {
                let check = if *checked { MF_CHECKED } else { 0 };
                let gray = if *enabled { 0 } else { MF_GRAYED };
                AppendMenuW(menu, MF_STRING | check | gray, *id, wide(text).as_ptr());
            }
            // A tray menu only closes on an outside click if its window is in front.
            SetForegroundWindow(self.hwnd);
            let flags = flags | TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
            let picked = TrackPopupMenuEx(menu, flags, x, y, self.hwnd, null());
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            picked as usize
        }
    }

    fn tray_menu(&self, x: i32, y: i32) {
        let startup = self.prefs.startup();
        let start_text = match startup {
            Startup::Stale => "Start with Windows (update moved path)",
            Startup::Blocked => "Start with Windows (off in Windows settings)",
            _ => "Start with Windows",
        };
        let show_text = if self.visible() {
            "Hide panel"
        } else {
            "Show panel"
        };
        let topmost = self.topmost();
        let picked = self.menu(
            &[
                (MENU_TOGGLE, show_text, false, true),
                (MENU_TOPMOST, "Always on top", topmost, true),
                (MENU_STARTUP, start_text, startup == Startup::On, true),
                (MENU_QUIT, "Quit Rustery Monitor", false, true),
            ],
            x,
            y,
            TPM_BOTTOMALIGN,
        );
        match picked {
            MENU_TOGGLE => self.toggle(),
            MENU_TOPMOST => self.set_topmost(!topmost),
            MENU_STARTUP => self.toggle_startup(startup),
            MENU_QUIT => self.quit(),
            _ => {}
        }
    }

    fn set_topmost(&self, on: bool) {
        // SAFETY: plain call on our own window.
        unsafe {
            let place = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            SetWindowPos(self.hwnd, place, 0, 0, 0, 0, flags);
        }
        self.save("Topmost", on as i32);
    }

    fn toggle_startup(&self, now: Startup) {
        let result = match now {
            Startup::Blocked => {
                self.say("Turn Rustery Monitor on under Startup apps in Windows Settings.");
                return;
            }
            Startup::On => self.prefs.set_startup(false),
            Startup::Off | Startup::Stale | Startup::Error(_) => self.prefs.set_startup(true),
        };
        match result {
            Ok(()) => self.say(""),
            Err(code) => self.say(&format!(
                "Start with Windows was not changed. Windows reported error {code}."
            )),
        }
    }

    fn save(&self, name: &str, value: i32) {
        if self.prefs.get(name) == Some(value) {
            return;
        }
        if let Err(code) = self.prefs.set(name, value) {
            self.say(&format!(
                "A setting was not saved. Windows reported error {code}."
            ));
        }
    }

    /// Panel-wide message. Opens the panel so it can be read.
    fn say(&self, text: &str) {
        let changed = self.state.borrow().footer != text;
        self.state.borrow_mut().footer = text.into();
        if changed {
            self.render();
        }
        if !text.is_empty() && !self.visible() {
            self.show();
        }
    }

    fn quit(&self) {
        // SAFETY: plain call on our own window. Teardown happens in WM_DESTROY.
        unsafe { DestroyWindow(self.hwnd) };
    }

    // ---- actions ------------------------------------------------------------------------

    fn command(&self, id: usize) {
        match id {
            ID_CANCEL => self.close_confirm(),
            ID_CONFIRM => self.confirm(),
            ID_PICK_DESKTOP..=ID_PICK_BOTH => self.pick(PICKS[id - ID_PICK_DESKTOP]),
            ID_END..=102 => self.open_confirm(ROWS[id - ID_END]),
            ID_QUOTA..=132 => self.toggle_details(ROWS[id - ID_QUOTA]),
            ID_FRONT..=112 => self.bring_to_front(ROWS[id - ID_FRONT]),
            ID_CLOSE => self.hide(),
            _ => {}
        }
    }

    fn open_confirm(&self, row: Row) {
        self.state.borrow_mut().confirm = None;
        self.note(row, String::new());
        self.refresh();
        let opened = {
            let mut state = self.state.borrow_mut();
            state.confirm = Confirm::open(&state.scan, row);
            state.confirm.is_some()
        };
        if !opened {
            self.note(row, "Nothing to end. It has already closed.".into());
        }
        self.render();
        if opened {
            self.focus_safe();
        }
    }

    fn pick(&self, kinds: &[Kind]) {
        {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            state.confirm = state
                .confirm
                .take()
                .and_then(|open| open.pick(&state.scan, kinds));
        }
        self.render();
        self.focus_safe();
    }

    fn close_confirm(&self) {
        let Some(open) = self.state.borrow_mut().confirm.take() else {
            return;
        };
        self.render();
        self.focus_row(open.row);
    }

    /// Back to the button that opened the choice, or its neighbour if that is disabled.
    fn focus_row(&self, row: Row) {
        let c = &self.controls.rows[index(row)];
        // SAFETY: plain focus calls on our own controls.
        unsafe {
            let usable = IsWindowVisible(c.end) != 0 && IsWindowEnabled(c.end) != 0;
            SetFocus(if usable { c.end } else { c.quota });
        }
    }

    fn confirm(&self) {
        let before = self.state.borrow().confirm.clone();
        // Look again right now. A changed selection stays open and asks again.
        self.refresh();
        let Some(open) = self.state.borrow().confirm.clone() else {
            return;
        };
        if before.is_none_or(|b| b.targets != open.targets) || open.kinds.is_empty() {
            return;
        }
        let op = {
            let mut state = self.state.borrow_mut();
            state.next_op += 1;
            state.confirm = None;
            state.ending[index(open.row)] = Some(state.next_op);
            state.next_op
        };
        self.note(open.row, String::new());
        self.render();
        self.focus_row(open.row);

        let (row, targets) = (open.row, open.targets);
        let (me, rules, sender) = (self.me.clone(), self.rules.clone(), self.results.0.clone());
        let hwnd = self.hwnd as isize;
        let worker = std::thread::Builder::new().spawn(move || {
            let outcomes = me.stop(&rules, &targets, STOP_LIMIT);
            let sent = sender.send(Stopped {
                op,
                row,
                targets,
                outcomes,
            });
            if sent.is_ok() {
                // If this wakeup fails, the next refresh collects the result.
                // SAFETY: a stale hwnd only makes the post fail.
                unsafe { PostMessageW(hwnd as HWND, WM_STOPPED, 0, 0) };
            }
        });
        if let Err(error) = worker {
            self.state.borrow_mut().ending[index(row)] = None;
            self.note(row, format!("Nothing was stopped. {error}"));
            self.render();
        }
    }

    /// Take in finished stops. Returns whether there were any.
    fn drain_results(&self) -> bool {
        let finished: Vec<Stopped> = self.results.1.try_iter().collect();
        let mut any = false;
        for done in finished {
            let i = index(done.row);
            if self.state.borrow().ending[i] != Some(done.op) {
                continue; // a stale completion
            }
            any = true;
            let after = self.me.scan(&self.rules);
            let text = model::report(done.row, &done.targets, &done.outcomes, &after);
            let mut state = self.state.borrow_mut();
            state.scan = after;
            state.ending[i] = None;
            let status = Self::status(&state, done.row);
            state.notes[i] = Some((text, status));
        }
        any
    }

    /// The row under a place on screen, or holding a control.
    fn row_at(&self, control: HWND, place: Option<(i32, i32)>) -> Option<Row> {
        let holds = |r: &RowControls| {
            [r.name, r.groups, r.quota, r.note, r.detail, r.end].contains(&control)
        };
        if let Some(i) = self.controls.rows.iter().position(holds) {
            return Some(ROWS[i]);
        }
        let (x, y) = place?;
        let origin = self.position();
        let (x, y) = (x - origin.0, y - origin.1);
        let areas = self.state.borrow().areas;
        let i = areas
            .iter()
            .position(|[l, t, r, b]| (*l..*r).contains(&x) && (*t..*b).contains(&y))?;
        Some(ROWS[i])
    }

    /// Right-click on a row, or the Menu key on one of its buttons.
    fn context_menu(&self, control: HWND, lparam: LPARAM) {
        let pointed = (lparam != -1).then(|| {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = (lparam >> 16 & 0xFFFF) as i16 as i32;
            (x, y)
        });
        let Some(row) = self.row_at(control, pointed) else {
            return;
        };
        let (x, y) = pointed.unwrap_or_else(|| {
            let mut rect = RECT::default();
            // SAFETY: valid output.
            unsafe { GetWindowRect(control, &mut rect) };
            (rect.left, rect.bottom)
        });
        let desktop = self.state.borrow().scan.count(row.desktop()) > 0;
        let text = match row {
            Row::Claude => "Bring Claude Desktop to front",
            _ => "Bring to front",
        };
        let items = [(MENU_FRONT, text, false, desktop)];
        if self.menu(&items, x, y, TPM_LEFTALIGN) == MENU_FRONT {
            self.bring_to_front(row);
        }
    }

    fn bring_to_front(&self, row: Row) {
        self.refresh();
        let owners: Vec<Instance> = {
            let state = self.state.borrow();
            let live = state.scan.live.iter().copied();
            live.filter(|i| i.kind == row.desktop()).collect()
        };
        let text = match win::app_window(&owners) {
            None => "No window to bring forward.",
            Some((hwnd, owner)) => {
                // The window and its process are checked again right before use.
                if !self.me.still(&self.rules, &owner) || win::window_pid(hwnd) != owner.pid {
                    "Its window just closed."
                } else {
                    // SAFETY: plain calls. A window that closes meanwhile only makes them fail.
                    unsafe {
                        if IsIconic(hwnd) != 0 {
                            ShowWindowAsync(hwnd, SW_RESTORE);
                        }
                        SetForegroundWindow(hwnd);
                        SetTimer(self.hwnd, TIMER_FOCUS, FOCUS_CHECK_MS, None);
                    }
                    self.state.borrow_mut().fronting = Some((hwnd, owner, row));
                    ""
                }
            }
        };
        self.note(row, text.into());
        self.render();
    }

    /// A moment after asking: did Windows actually switch?
    fn check_front(&self) {
        // SAFETY: plain call on our own timer.
        unsafe { KillTimer(self.hwnd, TIMER_FOCUS) };
        let Some((hwnd, owner, row)) = self.state.borrow_mut().fronting.take() else {
            return;
        };
        // SAFETY: plain query.
        if win::window_pid(unsafe { GetForegroundWindow() }) == owner.pid {
            return;
        }
        let text = if win::window_pid(hwnd) != owner.pid || !self.me.still(&self.rules, &owner) {
            "Its window just closed."
        } else {
            let info = FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd,
                dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
                uCount: 3,
                dwTimeout: 0,
            };
            // SAFETY: a sized struct for a window that was just checked.
            unsafe { FlashWindowEx(&info) };
            "Windows kept it in the background. Its taskbar button is flashing."
        };
        self.note(row, text.into());
        self.render();
    }

    // ---- window messages ----------------------------------------------------------------

    fn handle(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_PAINT => self.paint(),
            WM_TIMER if wparam == TIMER_REFRESH => {
                // A tick can still be queued after hiding.
                if self.visible() {
                    self.ask_quota();
                    self.watch_wallpaper();
                    self.refresh();
                }
            }
            WM_TIMER if wparam == TIMER_REVEAL => self.show(),
            WM_TIMER if wparam == TIMER_WALL => self.wallpaper_settled(),
            WM_TIMER if wparam == TIMER_FOCUS => self.check_front(),
            WM_COMMAND if wparam >> 16 == 0 => self.command(wparam & 0xFFFF),
            WM_ERASEBKGND => return Some(1),
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                return self.label_brush(wparam as HDC, lparam as HWND);
            }
            WM_NOTIFY => {
                // SAFETY: lparam is an NMHDR for every notification, and the larger struct for
                // a button's custom draw.
                unsafe {
                    if (*(lparam as *const NMHDR)).code != NM_CUSTOMDRAW {
                        return None;
                    }
                    return Some(self.draw_button(&*(lparam as *const NMCUSTOMDRAW)));
                }
            }
            // Any place that is not a button drags the panel.
            WM_NCHITTEST => return Some(HTCAPTION as LRESULT),
            WM_NCRBUTTONUP => self.context_menu(null_mut(), lparam),
            WM_CONTEXTMENU => self.context_menu(wparam as HWND, lparam),
            WM_DRAWITEM => {
                // SAFETY: lparam is a DRAWITEMSTRUCT for this message.
                let draw = unsafe { &*(lparam as *const DRAWITEMSTRUCT) };
                if draw.CtlType != ODT_STATIC {
                    return None;
                }
                self.draw_label(draw);
                return Some(1);
            }
            WM_ACTIVATE => {
                // SAFETY: plain focus calls.
                unsafe {
                    if wparam & 0xFFFF == WA_INACTIVE as usize {
                        let focus = GetFocus();
                        if IsChild(self.hwnd, focus) != 0 {
                            self.state.borrow_mut().last_focus = Some(focus);
                        }
                    }
                }
                return None;
            }
            WM_SETFOCUS => {
                let last = self.state.borrow().last_focus;
                // SAFETY: plain focus calls on our own controls.
                unsafe {
                    let usable = |h: &HWND| IsWindowVisible(*h) != 0 && IsWindowEnabled(*h) != 0;
                    let first = || GetNextDlgTabItem(self.hwnd, null_mut(), 0);
                    SetFocus(last.filter(usable).unwrap_or_else(first));
                }
            }
            WM_ENTERSIZEMOVE => self.state.borrow_mut().moving = true,
            WM_MOVE => {
                if self.state.borrow().moving {
                    self.follow();
                }
            }
            WM_EXITSIZEMOVE => {
                let mut rect = RECT::default();
                // SAFETY: valid output.
                unsafe { GetWindowRect(self.hwnd, &mut rect) };
                {
                    let mut state = self.state.borrow_mut();
                    state.moving = false;
                    state.anchor = (rect.left, rect.top);
                }
                self.save("X", rect.left);
                self.save("Y", rect.top);
                self.layout();
            }
            WM_DPICHANGED => {
                // SAFETY: lparam is a RECT supplied by Windows for this message.
                let rect = unsafe { *(lparam as *const RECT) };
                if self.state.borrow().moving {
                    // SAFETY: plain call on our own window.
                    unsafe {
                        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE;
                        SetWindowPos(self.hwnd, null_mut(), rect.left, rect.top, 0, 0, flags);
                    }
                }
                self.load_fonts();
                self.layout();
            }
            WM_DISPLAYCHANGE => {
                self.layout();
                self.wallpaper_may_have_changed();
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
                self.load_fonts();
                self.layout();
                self.wallpaper_may_have_changed();
                return None;
            }
            WM_CLOSE => self.hide(),
            WM_TRAY => self.tray_message(lparam, wparam),
            WM_SHOW_PANEL => self.show(),
            WM_STOPPED => {
                if self.drain_results() {
                    self.render();
                }
            }
            WM_DESTROY => {
                // SAFETY: plain calls on our own window and icon.
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &self.tray_data());
                    KillTimer(self.hwnd, TIMER_REFRESH);
                    PostQuitMessage(0);
                }
            }
            WM_QUOTA => {
                self.drain_answers();
                self.render();
            }
            m if m == self.taskbar_created => {
                let ok = self.ensure_tray();
                self.render();
                if !ok {
                    self.show();
                }
            }
            _ => return None,
        }
        Some(0)
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        let f = self.fonts.get();
        // SAFETY: our own objects, no longer in use once the window is gone.
        unsafe {
            for font in [f.small, f.body, f.strong, f.name, f.figures] {
                DeleteObject(font);
            }
            DestroyIcon(self.icon);
        }
    }
}

/// A Rust panic here aborts the process. It cannot unwind into Windows.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ui = UI.with(|slot| slot.borrow().clone());
    let ui = ui.filter(|ui| ui.hwnd == hwnd);
    if msg == WM_NCDESTROY {
        drop(UI.with(|slot| slot.borrow_mut().take()));
    }
    match ui.and_then(|ui| ui.handle(msg, wparam, lparam)) {
        Some(result) => result,
        // SAFETY: forwarding the arguments Windows gave us.
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn draw_text(
    canvas: &Canvas,
    text: &[u16],
    rect: &mut RECT,
    font: HFONT,
    ink: u32,
    flags: DRAW_TEXT_FORMAT,
) {
    // SAFETY: the length is the text's, and the old font goes back before the canvas is freed.
    unsafe {
        let old = SelectObject(canvas.dc, font);
        SetTextColor(canvas.dc, glass::swap(ink));
        let (ptr, len) = (text.as_ptr(), text.len() as i32);
        DrawTextW(canvas.dc, ptr.cast_mut(), len, rect, flags | DT_NOPREFIX);
        SelectObject(canvas.dc, old);
    }
}

/// Three stacked rows: the panel in miniature.
fn make_icon(size: i32) -> HICON {
    let size = size.max(16);
    let mut pixels = vec![0u32; (size * size) as usize];
    for y in 0..size {
        for x in 0..size {
            let (u, v) = (x * 16 / size, y * 16 / size);
            let in_row = matches!(v, 2..=4 | 7..=9 | 12..=14);
            let mark = in_row && matches!(u, 1..=3);
            let bar = matches!(v, 3 | 8 | 13) && matches!(u, 6..=14);
            // A dark plate keeps it readable on light and dark taskbars.
            pixels[(y * size + x) as usize] = if mark || bar {
                0xFFFF_FFFF
            } else {
                0xFF20_2020
            };
        }
    }
    let mask = vec![0u8; ((size + 15) / 16 * 2 * size) as usize];
    // SAFETY: both bitmaps match the sizes given, and are freed once the icon has copied them.
    unsafe {
        let color = CreateBitmap(size, size, 1, 32, pixels.as_ptr().cast());
        let mask = CreateBitmap(size, size, 1, 1, mask.as_ptr().cast());
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

/// Accessible names for buttons whose visible text does not say which row they act on.
struct AccNames(*mut *const AccVtbl);

#[repr(C)]
struct AccVtbl {
    unknown: [*const c_void; 2],
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    skipped: [*const c_void; 4],
    set_hwnd_prop_str: unsafe extern "system" fn(
        this: *mut c_void,
        hwnd: HWND,
        object: u32,
        child: u32,
        property: GUID,
        text: *const u16,
    ) -> i32,
}

impl AccNames {
    fn new() -> Self {
        const IID: GUID = GUID::from_u128(0x6e26e776_04f0_495d_80e4_3330352e3169);
        let mut raw: *mut c_void = null_mut();
        // SAFETY: raw stays null if the object is unavailable, and every use checks that.
        unsafe {
            CoCreateInstance(
                &CAccPropServices,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID,
                &mut raw,
            )
        };
        Self(raw.cast())
    }

    fn set(&self, hwnd: HWND, name: &str) {
        const NAME: GUID = GUID::from_u128(0x608d3df8_8128_4aa7_a428_f55e49267291);
        if self.0.is_null() {
            return;
        }
        // SAFETY: a live IAccPropServices. SetHwndPropStr is the eighth method.
        unsafe {
            ((**self.0).set_hwnd_prop_str)(
                self.0.cast(),
                hwnd,
                OBJID_CLIENT as u32,
                0,
                NAME,
                wide(name).as_ptr(),
            )
        };
    }
}

impl Drop for AccNames {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: releases the one reference taken in new.
            unsafe { ((**self.0).release)(self.0.cast()) };
        }
    }
}
