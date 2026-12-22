#![no_std]
#![forbid(unsafe_code)]

use display::font::{
    Alignment, FontFamily, FontSize, FontWeight, LineSpacing, Margins, TypeSettings,
};
use display::{epd::RefreshMode, Rect};

pub const SETTINGS_ITEMS: u8 = 10;
/// The last Settings row opens the firmware picker instead of cycling a value.
const FIRMWARE_UPDATE_ROW: u16 = SETTINGS_ITEMS as u16 - 1;
pub const MAX_SD_CHAPTERS: usize = 128;
pub const FIRST_SD_BOOK_ID: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderSource {
    BuiltIn { book_id: u32 },
    Sd { index: u16 },
}

impl ReaderSource {
    pub fn from_book_id(book_id: u32) -> Self {
        if book_id >= FIRST_SD_BOOK_ID {
            Self::Sd {
                index: book_id
                    .saturating_sub(FIRST_SD_BOOK_ID)
                    .min(u16::MAX as u32) as u16,
            }
        } else {
            Self::BuiltIn { book_id }
        }
    }

    pub const fn sd(index: u16) -> Self {
        Self::Sd { index }
    }

    pub const fn book_id(self) -> u32 {
        match self {
            Self::BuiltIn { book_id } => book_id,
            Self::Sd { index } => FIRST_SD_BOOK_ID + index as u32,
        }
    }

    pub const fn sd_index(self) -> Option<u16> {
        match self {
            Self::BuiltIn { .. } => None,
            Self::Sd { index } => Some(index),
        }
    }

    pub const fn is_sd(self) -> bool {
        matches!(self, Self::Sd { .. })
    }
}

/// Number of most-recently-opened or newly-added books kept pinned above the
/// A-Z shelf in Library (`CATALOG.BIN` v7).
pub const RECENT_BOOK_CAP: u16 = 4;

/// Remap a catalog index after promoting record `from` to index 0.
///
/// When `evicted_to` is `None`, the recent band was not full (or `from` was
/// already inside it), so `0..from` shifts down by 1. When `evicted_to` is
/// `Some(target)`, the recent band was full at [`RECENT_BOOK_CAP`]: `0..cap-1`
/// shifts down by 1, the evicted slot `cap-1` moves into its sorted A-Z slot
/// `target`, and entries between `from` and `target` shift by 1.
pub const fn remap_promoted_index(index: u16, from: u16, evicted_to: Option<u16>) -> u16 {
    if index == from {
        return 0;
    }
    match evicted_to {
        None => {
            if index < from {
                index + 1
            } else {
                index
            }
        }
        Some(target) => {
            let cap_last = RECENT_BOOK_CAP - 1;
            if index < cap_last {
                index + 1
            } else if index == cap_last {
                target
            } else if target < from && index >= target && index < from {
                index + 1
            } else if target > from && index > from && index <= target {
                index - 1
            } else {
                index
            }
        }
    }
}

/// Remap a `book_id` after promoting SD catalog record `from` to index 0.
pub fn remap_promoted_book_id(book_id: u32, from: u16, evicted_to: Option<u16>) -> u32 {
    match ReaderSource::from_book_id(book_id) {
        ReaderSource::Sd { index } => {
            ReaderSource::sd(remap_promoted_index(index, from, evicted_to)).book_id()
        }
        ReaderSource::BuiltIn { .. } => book_id,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Power,
    Back,
    Confirm,
    Previous,
    Next,
    PagePrevious,
    PageNext,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Sample {
        button: Option<Button>,
        aux_raw: u16,
        nav_raw: u16,
        page_raw: u16,
        battery_mv: u16,
        battery_percent: u8,
    },
}

impl InputEvent {
    pub const fn button(button: Button) -> Self {
        Self::Sample {
            button: Some(button),
            aux_raw: 2000,
            nav_raw: 0,
            page_raw: 0,
            battery_mv: 4000,
            battery_percent: 77,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderKind {
    Boot,
    Page,
    Battery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayOrientation {
    LandscapeButtonsBottom,
    LandscapeButtonsTop,
    PortraitButtonsLeft,
    PortraitButtonsRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppView {
    Home,
    Library,
    Reading,
    Chapters,
    Wireless,
    Settings,
    FirmwareUpdate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareUpdateStatus {
    Scanning,
    Ready,
    Empty,
    Confirming,
    Staging,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeAction {
    Read,
    Files,
    Wireless,
    Settings,
}

/// Where the front page-turn pair sits. The front row is two pairs —
/// back/confirm and previous/next. `PagesLeft` exchanges the pairs whole,
/// keeping each pair's internal order, for readers whose thumb rests on
/// the other end of the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontButtons {
    PagesRight,
    PagesLeft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshPolicy {
    /// Page turns ride the fast refresh; waking onto the sleep screen this
    /// firmware drew takes the one-flicker clean.
    FastOnly,
    /// As `FastOnly`, but every wake takes the deep multi-flash full
    /// waveform.
    FullOnWake,
    /// As `FastOnly`, plus a clean after every `DEFAULT_FULL_REFRESH_INTERVAL`
    /// fast turns.
    FullEveryTen,
}

/// Fast refreshes between periodic cleans under `FullEveryTen`: nine fast
/// turns, then the tenth page cleans (a one-flicker FastClean, not the
/// multi-flash Full).
pub const DEFAULT_FULL_REFRESH_INTERVAL: u8 = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshPlanner {
    screen_on: bool,
    fast_refreshes: u8,
    last_request: Option<RenderRequest>,
    fast_refresh_enabled: bool,
    full_refresh_interval: u8,
    panel_shows_sleep_screen: bool,
    /// The panel shows a reader loading plate, which the page it stands
    /// in for replaces whole.
    panel_shows_loading_plate: bool,
}

impl Default for RefreshPlanner {
    fn default() -> Self {
        Self::new()
    }
}

impl RefreshPlanner {
    pub const fn new() -> Self {
        Self {
            screen_on: false,
            fast_refreshes: 0,
            last_request: None,
            fast_refresh_enabled: true,
            full_refresh_interval: DEFAULT_FULL_REFRESH_INTERVAL,
            panel_shows_sleep_screen: false,
            panel_shows_loading_plate: false,
        }
    }

    pub const fn with_fast_refresh_enabled(mut self, enabled: bool) -> Self {
        self.fast_refresh_enabled = enabled;
        self
    }

    pub const fn screen_on(&self) -> bool {
        self.screen_on
    }

    pub const fn last_request(&self) -> Option<RenderRequest> {
        self.last_request
    }

    pub fn mode_for(&self, request: RenderRequest) -> RefreshMode {
        let Some(last) = self.last_request else {
            // Cold boot leaves unknown pixels on the panel; only the deep
            // full waveform reliably clears them. After a display sleep the
            // panel still shows the sleep screen this firmware drew, so the
            // one-flicker clean is enough to wake, unless the reader asked
            // for the full waveform on every wake. A fast refresh would
            // leave the sleep screen showing through the page.
            return if self.fast_refresh_enabled
                && self.panel_shows_sleep_screen
                && request.refresh_policy != RefreshPolicy::FullOnWake
            {
                RefreshMode::FastClean
            } else {
                RefreshMode::Full
            };
        };
        if !self.fast_refresh_enabled || !self.screen_on {
            return RefreshMode::Full;
        }
        // A type-settings or orientation change redraws whole text columns;
        // the clean pass avoids fast-diff ghosting across the page.
        if request.orientation != last.orientation
            || request.font_size != last.font_size
            || request.line_spacing != last.line_spacing
            || request.font_weight != last.font_weight
            || request.font_family != last.font_family
            || request.custom_font_index != last.custom_font_index
            || request.alignment != last.alignment
            || request.margins != last.margins
        {
            return RefreshMode::FastClean;
        }
        // A change of view redraws the whole screen, and a fast refresh
        // only drives the pixels that differ, which leaves the old view
        // showing through. The panel state is known (the frame just shown),
        // so the one-flicker clean suffices and the multi-flash full
        // waveform stays reserved for boot and sleep.
        if request.view != last.view
            || request.book_id != last.book_id
            || self.panel_shows_loading_plate
            || Self::needs_clean_library_refresh(request, last)
        {
            return RefreshMode::FastClean;
        }
        if request.refresh_policy == RefreshPolicy::FullEveryTen
            && self.fast_refreshes >= self.full_refresh_interval
        {
            RefreshMode::FastClean
        } else {
            RefreshMode::Fast
        }
    }

    pub fn record_render(&mut self, request: RenderRequest, mode: RefreshMode) {
        self.screen_on = true;
        self.last_request = Some(request);
        self.panel_shows_sleep_screen = false;
        self.panel_shows_loading_plate = false;
        if mode == RefreshMode::Fast {
            self.fast_refreshes = self.fast_refreshes.saturating_add(1);
        } else {
            self.fast_refreshes = 0;
        }
    }

    /// As [`record_render`](Self::record_render), for a reader loading
    /// plate: it shares the page's view and book, but the page that follows
    /// replaces it whole, so that paint cleans as a change of view would.
    pub fn record_loading_plate(&mut self, request: RenderRequest, mode: RefreshMode) {
        self.record_render(request, mode);
        self.panel_shows_loading_plate = true;
    }

    /// The panel now shows the sleep screen. Also called at boot when the
    /// chip woke from a deep sleep that left that screen up, since the
    /// planner itself does not survive the reboot.
    pub fn record_sleep(&mut self) {
        self.screen_on = false;
        self.fast_refreshes = 0;
        self.last_request = None;
        self.panel_shows_sleep_screen = true;
        self.panel_shows_loading_plate = false;
    }

    /// The panel's state is no longer known (a sleep transition failed part
    /// way, or the controller may have powered down). The next render
    /// re-initialises the controller and paints with a full refresh.
    pub fn record_panel_unknown(&mut self) {
        self.screen_on = false;
        self.fast_refreshes = 0;
        self.last_request = None;
        self.panel_shows_sleep_screen = false;
        self.panel_shows_loading_plate = false;
    }

    fn needs_clean_library_refresh(request: RenderRequest, last: RenderRequest) -> bool {
        // Only the library list actually redraws when the scan count moves;
        // other views repaint identical pixels and can ride the partial.
        request.view == AppView::Library && request.library_count != last.library_count
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderRequest {
    pub kind: RenderKind,
    pub view: AppView,
    pub page: u32,
    pub page_count: u32,
    pub chapter: u16,
    pub selection: u16,
    pub book_id: u32,
    pub orientation: DisplayOrientation,
    pub front_buttons: FrontButtons,
    pub refresh_policy: RefreshPolicy,
    pub font_size: FontSize,
    pub line_spacing: LineSpacing,
    pub font_weight: FontWeight,
    pub font_family: FontFamily,
    pub custom_font_index: u8,
    pub alignment: Alignment,
    pub margins: Margins,
    pub last_button: Option<Button>,
    pub aux_raw: u16,
    pub nav_raw: u16,
    pub page_raw: u16,
    pub battery_mv: u16,
    pub battery_percent: u8,
    pub library_count: u16,
    pub firmware_count: u16,
    pub firmware_status: FirmwareUpdateStatus,
    pub sync_status: SyncStatus,
    /// Saved network name for the Wireless screen; len 0 when none.
    pub wifi_ssid: [u8; 32],
    pub wifi_ssid_len: u8,
    pub dirty: Rect,
}

impl RenderRequest {
    /// The reader type settings this frame was requested under.
    pub fn type_settings(&self) -> TypeSettings {
        TypeSettings {
            size: self.font_size,
            spacing: self.line_spacing,
            weight: self.font_weight,
            family: self.font_family,
            alignment: self.alignment,
            margins: self.margins,
        }
    }

    /// The request fields a reading page from the card is drawn from, or
    /// `None` for any other render (see [`ReadingPageKey`]).
    pub fn reading_page_key(&self) -> Option<ReadingPageKey> {
        (self.view == AppView::Reading && ReaderSource::from_book_id(self.book_id).is_sd()).then(
            || ReadingPageKey {
                book_id: self.book_id,
                page: self.page,
                orientation: self.orientation,
                type_settings: self.type_settings(),
                custom_font_index: self.custom_font_index,
            },
        )
    }
}

/// Every field of a [`RenderRequest`] that the firmware's reading page for
/// a card book reads (`fw::views::draw_sd_reader_page` and the helpers it
/// calls): the book, to find it in the store; the page; the orientation,
/// which picks the drawing frame and which side the page counter sits on;
/// and the type settings, which must match the store's layout before the
/// page is drawn at all. Everything else on the page comes from the reader
/// store. The other request fields are never read there: `kind`,
/// `refresh_policy` and `dirty` only steer the refresh, `chapter`,
/// `selection`, `page_count`, `front_buttons`, the battery and library
/// counts, the firmware and sync fields and the Wi-Fi name belong to other
/// views, and `last_button` and the raw ADC values feed a debug overlay
/// that is compiled out. Those per-press fields differ between two
/// requests for the same page, so the display task compares this key, not
/// whole requests, when it decides that a page it drew ahead of a press is
/// the page the press asks for. A field the reading page starts to read
/// belongs here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingPageKey {
    pub book_id: u32,
    pub page: u32,
    pub orientation: DisplayOrientation,
    pub type_settings: TypeSettings,
    pub custom_font_index: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayCommand {
    Render(RenderRequest),
    /// The render a Next press is expected to send while reading, offered
    /// once the page on screen has settled and nothing else is in flight,
    /// so the display task can draw it and load it into the panel ahead of
    /// the press. `presses` is the firmware's button-press count
    /// when the app predicted it: any later press makes it stale.
    StageNext {
        request: RenderRequest,
        presses: u32,
    },
    Sleep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageCommand {
    LoadCatalogCache,
    RefreshCatalog,
    OpenBook {
        request_id: u32,
        book_id: u32,
        index: u16,
        chapter: u16,
        target_pages: u16,
        type_settings: TypeSettings,
        custom_font_index: u8,
        /// Paginate into the portrait page box. Rides beside the type
        /// settings because it changes wrap points the same way.
        portrait: bool,
    },
    ExtendSection {
        request_id: u32,
        book_id: u32,
        index: u16,
        chapter: u16,
        target_pages: u16,
        type_settings: TypeSettings,
        custom_font_index: u8,
        portrait: bool,
    },
    /// Load the full chapter list (TOC.BIN) into the reader's section buffer
    /// for the Chapters overview. The reading section reloads on exit.
    LoadChapters {
        request_id: u32,
        book_id: u32,
        index: u16,
    },
    /// Jump to a chapter from the overview. The display task resolves the
    /// chapter's start page from the on-disk TOC (the reducer's chapter-page
    /// map is capped at 128) and loads that section.
    JumpChapter {
        request_id: u32,
        book_id: u32,
        index: u16,
        chapter: u16,
        type_settings: TypeSettings,
        custom_font_index: u8,
        portrait: bool,
    },
    StoreProgress(PersistedAppState),
    /// Hand the EPUB scratch to the wifi task as sync-session heap. One
    /// way: after this the display task refuses scratch-using commands
    /// until the session's software reset reboots the reader.
    LoanSyncMemory,
    /// Persist the credentials captured by the onboarding portal to
    /// /XTEINK/WIFI.BIN. Allowed during a sync session: it is the portal
    /// that sends it.
    StoreWifiCredentials(WifiCredentials),
    /// Delete /XTEINK/WIFI.BIN. Sent when the user confirms "forget" on
    /// the Wireless screen, which is only reachable before the radio
    /// starts, so it never runs during a sync session.
    ForgetWifiCredentials,
    /// Scan the card root for app-image `.BIN` files shown by the firmware
    /// update picker.
    ScanFirmwareFiles,
    /// Persist the selected firmware catalog entry and reboot into the
    /// boot-time validator/flasher after the confirmation screen settles.
    StageFirmwareUpdate {
        index: u16,
    },
    /// Enter the interruptible upload session: the display task writes
    /// browser-sent books to /BOOKS until sleep or wireless Exit closes it.
    /// Sent by the wifi task at the first upload.
    ReceiveUpload,
}

impl StorageCommand {
    /// A reader request to try again for the page it resolved to, `page`,
    /// once the request has been worked out but not yet answered (a press
    /// abandoned the wait for the page's images). The page itself is asked
    /// for, so the retry means what the request did even though the pins
    /// that resolved it (the text start of a first open, the place a
    /// relayout kept) are spent. `None` for commands that are not reader
    /// requests.
    pub fn retry_at_page(self, page: u32) -> Option<Self> {
        let (request_id, book_id, index, chapter, type_settings, custom_font_index, portrait) =
            match self {
                Self::OpenBook {
                    request_id,
                    book_id,
                    index,
                    chapter,
                    type_settings,
                    custom_font_index,
                    portrait,
                    ..
                }
                | Self::ExtendSection {
                    request_id,
                    book_id,
                    index,
                    chapter,
                    type_settings,
                    custom_font_index,
                    portrait,
                    ..
                }
                | Self::JumpChapter {
                    request_id,
                    book_id,
                    index,
                    chapter,
                    type_settings,
                    custom_font_index,
                    portrait,
                } => (
                    request_id,
                    book_id,
                    index,
                    chapter,
                    type_settings,
                    custom_font_index,
                    portrait,
                ),
                _ => return None,
            };
        Some(Self::ExtendSection {
            request_id,
            book_id,
            index,
            chapter,
            target_pages: page.min(u32::from(u16::MAX)) as u16,
            type_settings,
            custom_font_index,
            portrait,
        })
    }

    /// Remap any embedded SD book index/id after promoting catalog record
    /// `from` to index 0.
    pub fn remap_promoted_book(self, from: u16, evicted_to: Option<u16>) -> Self {
        match self {
            Self::OpenBook {
                request_id,
                book_id,
                index,
                chapter,
                target_pages,
                type_settings,
                custom_font_index,
                portrait,
            } => Self::OpenBook {
                request_id,
                book_id: remap_promoted_book_id(book_id, from, evicted_to),
                index: remap_promoted_index(index, from, evicted_to),
                chapter,
                target_pages,
                type_settings,
                custom_font_index,
                portrait,
            },
            Self::ExtendSection {
                request_id,
                book_id,
                index,
                chapter,
                target_pages,
                type_settings,
                custom_font_index,
                portrait,
            } => Self::ExtendSection {
                request_id,
                book_id: remap_promoted_book_id(book_id, from, evicted_to),
                index: remap_promoted_index(index, from, evicted_to),
                chapter,
                target_pages,
                type_settings,
                custom_font_index,
                portrait,
            },
            Self::LoadChapters {
                request_id,
                book_id,
                index,
            } => Self::LoadChapters {
                request_id,
                book_id: remap_promoted_book_id(book_id, from, evicted_to),
                index: remap_promoted_index(index, from, evicted_to),
            },
            Self::JumpChapter {
                request_id,
                book_id,
                index,
                chapter,
                type_settings,
                custom_font_index,
                portrait,
            } => Self::JumpChapter {
                request_id,
                book_id: remap_promoted_book_id(book_id, from, evicted_to),
                index: remap_promoted_index(index, from, evicted_to),
                chapter,
                type_settings,
                custom_font_index,
                portrait,
            },
            Self::StoreProgress(mut state) => {
                state.book_id = remap_promoted_book_id(state.book_id, from, evicted_to);
                Self::StoreProgress(state)
            }
            other => other,
        }
    }
}

/// The sync session's storage-admission rules. Granting the loan is one-way:
/// the EPUB scratch becomes radio heap, so every scratch-using storage command
/// is refused from then on and only the session-ending software reset brings
/// the reader pipeline back. Progress writes stay alive (they are cheap and
/// harmless), the portal stores credentials, and uploads only make sense
/// while the browser shelf is being served.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SyncSession {
    /// The reader pipeline owns the scratch; ordinary storage work runs.
    #[default]
    Idle,
    /// The scratch is loaned to the radio until the session-ending reset.
    Loaned,
}

impl SyncSession {
    /// Whether a storage command may run in the current session state.
    pub fn admits(&self, command: &StorageCommand) -> bool {
        match self {
            // Uploads arrive from the browser shelf, which only exists once
            // the session is serving; outside it the command is a stray.
            SyncSession::Idle => !matches!(command, StorageCommand::ReceiveUpload),
            SyncSession::Loaned => matches!(
                command,
                StorageCommand::StoreProgress(_)
                    | StorageCommand::StoreWifiCredentials(_)
                    | StorageCommand::ReceiveUpload
            ),
        }
    }

    /// Whether the session is running, i.e. the loan has been granted.
    /// Render-path catalog reads stop once this is true: the browser shelf
    /// may be rewriting the card underneath, and the visible surface is the
    /// Sync screen anyway.
    pub fn active(&self) -> bool {
        matches!(self, SyncSession::Loaned)
    }

    /// One-way transition: the display task has dismantled the scratch and
    /// shipped it to the wifi task.
    pub fn loan_granted(&mut self) {
        *self = SyncSession::Loaned;
    }
}

/// Station credentials as a bounded Copy message: what the onboarding
/// portal captures and what `/XTEINK/WIFI.BIN` stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCredentials {
    pub ssid: [u8; 32],
    pub ssid_len: u8,
    pub password: [u8; 64],
    pub password_len: u8,
}

impl WifiCredentials {
    pub fn from_strs(ssid: &str, password: &str) -> Option<Self> {
        if ssid.is_empty() || ssid.len() > 32 || password.len() > 64 {
            return None;
        }
        let mut record = Self {
            ssid: [0; 32],
            ssid_len: ssid.len() as u8,
            password: [0; 64],
            password_len: password.len() as u8,
        };
        record.ssid[..ssid.len()].copy_from_slice(ssid.as_bytes());
        record.password[..password.len()].copy_from_slice(password.as_bytes());
        Some(record)
    }

    pub fn ssid(&self) -> &str {
        core::str::from_utf8(&self.ssid[..self.ssid_len.min(32) as usize]).unwrap_or("")
    }

    pub fn password(&self) -> &str {
        core::str::from_utf8(&self.password[..self.password_len.min(64) as usize]).unwrap_or("")
    }

    pub fn ssid_message(&self) -> WifiSsid {
        WifiSsid {
            bytes: self.ssid,
            len: self.ssid_len,
        }
    }
}

/// A network name alone, as a bounded Copy message: what the Wireless
/// screen shows. Events carry this instead of `WifiCredentials` so the
/// password never travels further than the radio and the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiSsid {
    pub bytes: [u8; 32],
    pub len: u8,
}

impl WifiSsid {
    pub fn new(ssid: &str) -> Option<Self> {
        if ssid.is_empty() || ssid.len() > 32 {
            return None;
        }
        let mut message = Self {
            bytes: [0; 32],
            len: ssid.len() as u8,
        };
        message.bytes[..ssid.len()].copy_from_slice(ssid.as_bytes());
        Some(message)
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len.min(32) as usize]).unwrap_or("")
    }
}

// Bounded Copy messages by design: chapter_pages rides inside the event
// because firmware has no heap to box large variants into.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayEvent {
    Settled,
    Asleep,
    Failed,
    Library(LibraryEvent),
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryEvent {
    Scanned {
        count: u16,
    },
    /// The SD catalog moved book `from` to index 0 (most recently opened),
    /// optionally evicting the oldest recent book to `evicted_to` in the A-Z
    /// section. Remaps the active `book_id` (and Library cursor when visible)
    /// so the reducer stays in lockstep with `CATALOG.BIN`.
    BookPromoted {
        from: u16,
        evicted_to: Option<u16>,
    },
    Loaded {
        book_id: u32,
        pages: u32,
        chapters: u16,
        /// The chapter the reading page currently sits in, computed by the
        /// firmware over the whole book. Unlike `chapter_pages` (capped at
        /// `MAX_SD_CHAPTERS`), this tracks position into a long book so the
        /// colophon and chapter cursor do not stick past the cap.
        current_chapter: u16,
        chapter_pages: [u16; MAX_SD_CHAPTERS],
    },
    /// A readable prefix has grown; only `complete` makes `pages` a book total.
    PrefixLoaded {
        request_id: u32,
        book_id: u32,
        pages: u32,
        chapters: u16,
        current_chapter: u16,
        chapter_pages: [u16; MAX_SD_CHAPTERS],
        complete: bool,
        /// The resolved requested page, or None for progress without a page change.
        page: Option<u32>,
    },
    /// Idle-time preparation grew the open book's readable prefix. Counts
    /// only, without a repaint: the page on screen stays, though it may take
    /// a new number (`renumbered`, from and to) once a chapter laid out
    /// ahead of the rest is joined by the chapters before it.
    Prepared {
        book_id: u32,
        pages: u32,
        chapters: u16,
        chapter_pages: [u16; MAX_SD_CHAPTERS],
        complete: bool,
        renumbered: Option<(u32, u32)>,
    },
    /// Loading failed without establishing EOF; the readable prefix remains valid.
    ReaderLoadFailed {
        request_id: u32,
        book_id: u32,
    },
    ChapterPage {
        book_id: u32,
        chapter: u16,
        page: u32,
    },
    /// The firmware re-resolved the current chapter for the page just rendered,
    /// over the whole-book (uncapped) map. Sent on reading renders so the cursor
    /// keeps tracking past `MAX_SD_CHAPTERS` between section loads, where the
    /// reducer's own `sd_chapter_for_page` saturates. `page` is the page the
    /// chapter was resolved for: a cursor computed for an earlier render (a
    /// provisional page 0 drawn while an open resumed elsewhere) must not
    /// overwrite the chapter of the page now shown.
    ChapterCursor {
        book_id: u32,
        current_chapter: u16,
        page: u32,
    },
    CustomFont {
        count: u8,
    },
    FirmwareFiles {
        count: u16,
    },
    FirmwareStageFailed,
    Restored {
        book_id: u32,
        chapter: u16,
        page: u32,
        /// The book's total page count, read from the cache index header at
        /// restore so the Home progress bar has a denominator before the book
        /// is opened. 0 when unavailable (the bar keeps its fallback).
        page_count: u32,
        reading_orientation: u8,
        refresh_policy: u8,
        font_size: u8,
        line_spacing: u8,
        font_weight: u8,
        font_family: u8,
        custom_font_index: u8,
        front_buttons: u8,
        alignment: u8,
        margins: u8,
    },
}

impl LibraryEvent {
    /// Firmware rejects obsolete reader replies before applying their state changes.
    pub const fn reader_request_id(&self) -> Option<u32> {
        match *self {
            Self::PrefixLoaded { request_id, .. } | Self::ReaderLoadFailed { request_id, .. } => {
                Some(request_id)
            }
            _ => None,
        }
    }
}

/// Wi-Fi session lifecycle as shown on the Wireless screen. The wifi task
/// owns the radio and reports transitions back as `SyncEvent`s; the reducer
/// only records what the screen should say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    /// No Wi-Fi network is saved; Confirm starts the onboarding hotspot.
    NotConfigured,
    /// A network is saved and the radio is untouched; Confirm connects.
    Idle,
    /// "Forget this network" awaits its confirmation: Confirm deletes the
    /// saved credentials, Back cancels. Only reachable from Idle, so the
    /// radio is still untouched.
    ForgetPending,
    /// Confirm was pressed: the app shell must emit `SyncCommand::Start`.
    Starting,
    /// Direct-hotspot transfer was requested: the app shell must emit
    /// `SyncCommand::StartHotspot`.
    StartingHotspot,
    Connecting,
    /// Joined and DHCP-configured with this IPv4 address.
    Connected([u8; 4]),
    /// The onboarding hotspot is up; the screen shows the join QR.
    PortalUp,
    /// The direct-transfer hotspot is up at 192.168.4.1 serving the shelf
    /// without needing an external Wi-Fi router.
    HotspotUp,
    /// Connected and the book server answers at this address until the
    /// session ends.
    Serving([u8; 4]),
    /// The portal captured and stored credentials; a fresh session will
    /// use them after the reset.
    CredentialsSaved,
    Error(SyncError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncError {
    RadioInit,
    Join,
    Dhcp,
}

/// wifi task -> app task progress reports for the Wireless screen. The
/// display task also sends `NetworkSaved` once at boot, after reading
/// /XTEINK/WIFI.BIN, so the screen can name the saved network before any
/// session starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncEvent {
    /// A saved network exists (on the card or compiled in); the screen
    /// shows its name and offers connect/forget.
    NetworkSaved(WifiSsid),
    Connecting,
    Connected([u8; 4]),
    PortalUp,
    HotspotUp,
    Serving([u8; 4]),
    CredentialsSaved(WifiSsid),
    Failed(SyncError),
}

/// app task -> wifi task session control. Starting a session loans reader
/// memory to the radio irrevocably; Exit therefore maps to a software reset
/// on hardware once a session has started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncCommand {
    Start,
    StartHotspot,
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    Activity,
    DisplaySettled,
    DisplayAsleep,
    DisplayFailed,
    SleepNow,
}

/// Keep the display and power acknowledgements for a panel refresh paired.
/// A failed transfer must never advance the app render queue or authorize a
/// later power transition as though the panel had settled.
pub const fn display_refresh_outcome(success: bool) -> (DisplayEvent, PowerEvent) {
    if success {
        (DisplayEvent::Settled, PowerEvent::DisplaySettled)
    } else {
        (DisplayEvent::Failed, PowerEvent::DisplayFailed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersistedAppState {
    pub book_id: u32,
    pub chapter: u16,
    pub screen: u32,
    pub shell_orientation: u8,
    pub reading_orientation: u8,
    pub refresh_policy: u8,
    pub font_size: u8,
    pub line_spacing: u8,
    pub font_weight: u8,
    pub font_family: u8,
    pub custom_font_index: u8,
    pub front_buttons: u8,
    pub alignment: u8,
    pub margins: u8,
    pub source_hash: u32,
    pub source_size: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReducerContext {
    pub builtin_book_count: u8,
    pub builtin_chapter_count: u8,
}

impl ReducerContext {
    pub const fn new(builtin_book_count: u8, builtin_chapter_count: u8) -> Self {
        Self {
            builtin_book_count,
            builtin_chapter_count,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderState {
    pub view: AppView,
    pub page: u32,
    pub selection: u16,
    pub chapter: u16,
    pub book_id: u32,
    pub orientation: DisplayOrientation,
    pub front_buttons: FrontButtons,
    pub refresh_policy: RefreshPolicy,
    pub font_size: FontSize,
    pub line_spacing: LineSpacing,
    pub font_weight: FontWeight,
    pub font_family: FontFamily,
    pub alignment: Alignment,
    pub margins: Margins,
    pub custom_font_count: u8,
    pub custom_font_index: u8,
    pub last_button: Option<Button>,
    pub aux_raw: u16,
    pub nav_raw: u16,
    pub page_raw: u16,
    pub battery_mv: u16,
    pub battery_percent: u8,
    pub library_count: u16,
    pub firmware_count: u16,
    pub firmware_status: FirmwareUpdateStatus,
    pub sd_page_count: u32,
    pub sd_complete: bool,
    /// A forward turn waiting for the readable prefix to reach this page.
    pub pending_page: Option<u32>,
    pub sd_chapter_count: u16,
    pub sd_chapter_pages: [u16; MAX_SD_CHAPTERS],
    /// The restored book is to open as soon as its saved position arrives:
    /// set on a wake from a sleep that began on a reading page.
    pub read_request_pending: bool,
    pub sync_status: SyncStatus,
    /// The saved Wi-Fi network's name; len 0 means none is saved. Fed by
    /// `SyncEvent::NetworkSaved` at boot and `CredentialsSaved` from the
    /// portal, cleared by the forget flow.
    pub wifi_ssid: [u8; 32],
    pub wifi_ssid_len: u8,
    pub dirty: Rect,
}

impl ReaderState {
    pub const fn boot() -> Self {
        Self {
            view: AppView::Home,
            page: 0,
            selection: 0,
            chapter: 0,
            book_id: 1,
            orientation: DisplayOrientation::LandscapeButtonsBottom,
            front_buttons: FrontButtons::PagesRight,
            refresh_policy: RefreshPolicy::FastOnly,
            font_size: FontSize::Medium,
            line_spacing: LineSpacing::Normal,
            font_weight: FontWeight::Normal,
            font_family: FontFamily::Literata,
            alignment: Alignment::Justified,
            margins: Margins::Narrow,
            custom_font_count: 0,
            custom_font_index: 0,
            last_button: None,
            aux_raw: 0,
            nav_raw: 0,
            page_raw: 0,
            battery_mv: 0,
            battery_percent: 100,
            library_count: 0,
            firmware_count: 0,
            firmware_status: FirmwareUpdateStatus::Scanning,
            sd_page_count: 1,
            sd_complete: true,
            pending_page: None,
            sd_chapter_count: 1,
            sd_chapter_pages: [0; MAX_SD_CHAPTERS],
            read_request_pending: false,
            sync_status: SyncStatus::NotConfigured,
            wifi_ssid: [0; 32],
            wifi_ssid_len: 0,
            dirty: Rect::FULL,
        }
    }

    /// [`boot`](Self::boot) for a wake from a sleep that began on a reading
    /// page: the saved position opens that page again instead of Home.
    pub const fn boot_into_reading() -> Self {
        let mut state = Self::boot();
        state.read_request_pending = true;
        state
    }

    /// The saved network's name; empty when none is saved.
    pub fn wifi_ssid(&self) -> &str {
        core::str::from_utf8(&self.wifi_ssid[..self.wifi_ssid_len.min(32) as usize]).unwrap_or("")
    }

    pub fn wifi_network_saved(&self) -> bool {
        self.wifi_ssid_len > 0
    }

    pub fn apply_input(self, ctx: ReducerContext, event: InputEvent) -> Self {
        let InputEvent::Sample {
            button: raw_button,
            aux_raw,
            nav_raw,
            page_raw,
            battery_mv,
            battery_percent,
        } = event;
        let button = orient_button(
            self.orientation,
            swap_front_pairs(self.front_buttons, raw_button),
        );
        // Home is positional, not grammatical: its four actions direct-map
        // the physical key column, with the ordering itself ranked (continue
        // second from the top). The front-pair swap moves roles to the
        // resting thumb, but Home has no roles to move -- riding the swap
        // would demote continue to the far end and put wireless and settings
        // on the comfortable pair. So Home maps from the un-swapped keys and
        // reads the same for every user.
        let home_button = orient_button(self.orientation, raw_button);
        let mut next = self;
        next.last_button = button;
        next.aux_raw = aux_raw;
        next.nav_raw = nav_raw;
        next.page_raw = page_raw;
        next.battery_mv = battery_mv;
        next.battery_percent = battery_percent;
        next.dirty = Rect::FULL;

        match (self.view, button) {
            (_, None) => {}
            (_, Some(Button::Power)) => {}
            (AppView::Home, Some(_)) => {
                if let Some(home_button) = home_button {
                    next = apply_home_action(next, home_action_for_button(home_button));
                }
            }
            (AppView::Library, Some(Button::Next | Button::PageNext)) => {
                next.selection = wrap_next(self.selection, self.library_item_count(ctx));
            }
            (AppView::Library, Some(Button::Previous | Button::PagePrevious)) => {
                next.selection = wrap_prev(self.selection, self.library_item_count(ctx));
            }
            // Imprint key grammar: Back always zooms out one level,
            // Confirm always affirms the screen's primary action.
            (AppView::Library, Some(Button::Confirm)) => {
                if self.selection < self.library_count {
                    next.book_id = ReaderSource::sd(self.selection).book_id();
                    next.view = AppView::Reading;
                    next.chapter = 0;
                    next.selection = 0;
                    next.page = 0;
                    next.sd_page_count = 1;
                    next.sd_complete = false;
                    next.pending_page = None;
                    next.sd_chapter_count = 1;
                    next.sd_chapter_pages = [0; MAX_SD_CHAPTERS];
                    next.read_request_pending = false;
                }
            }
            (AppView::Library, Some(Button::Back)) => {
                next.view = AppView::Home;
                next.selection = 0;
                next.read_request_pending = false;
            }
            (AppView::Reading, Some(Button::Next | Button::PageNext)) => {
                next = next.turn_forward(ctx);
            }
            (AppView::Reading, Some(Button::Previous | Button::PagePrevious)) => {
                next.pending_page = None;
                if ReaderSource::from_book_id(self.book_id).is_sd() {
                    if self.page > 0 {
                        next.page = self.page - 1;
                    }
                    next.chapter = next.sd_chapter_for_page(next.page);
                    next.selection = next.chapter;
                } else {
                    next.chapter =
                        wrap_prev(self.chapter, (ctx.builtin_chapter_count as u16).max(1));
                    next.selection = next.chapter;
                    next.page = 0;
                }
            }
            (AppView::Reading, Some(Button::Confirm)) => {
                next.pending_page = None;
                next.view = AppView::Chapters;
                // `chapter` already tracks the reading position (kept current
                // by the firmware's Loaded event, un-capped); opening the list
                // lands the cursor there rather than on the saturated guess.
                next.selection = self.chapter;
            }
            (AppView::Reading, Some(Button::Back)) => {
                next.pending_page = None;
                next.view = AppView::Home;
                next.selection = 0;
            }
            (AppView::Chapters, Some(Button::Next | Button::PageNext)) => {
                next.selection = wrap_next(self.selection, self.chapter_item_count(ctx));
            }
            (AppView::Chapters, Some(Button::Previous | Button::PagePrevious)) => {
                next.selection = wrap_prev(self.selection, self.chapter_item_count(ctx));
            }
            (AppView::Chapters, Some(Button::Confirm)) => {
                next.chapter = self.selection;
                next.page = if ReaderSource::from_book_id(self.book_id).is_sd() {
                    // The resident map stops at MAX_SD_CHAPTERS; chapters past
                    // it resolve their page from the on-disk TOC like an
                    // unprepared one, never as page 0 of the book.
                    let target = self
                        .sd_chapter_pages
                        .get(self.selection as usize)
                        .copied()
                        .unwrap_or(u16::MAX);
                    if target == u16::MAX {
                        // No known page for this chapter (not prepared yet,
                        // or past the resident map). Keep the displayed
                        // position until the jump resolves. Selection carries
                        // the requested chapter to storage; chapter/page
                        // remain safe for Back, sleep, and progress.
                        next.chapter = self.chapter;
                        self.page
                    } else {
                        u32::from(target)
                    }
                } else {
                    0
                };
                next.view = AppView::Reading;
            }
            (AppView::Chapters, Some(Button::Back)) => {
                next.selection = self.chapter;
                next.view = AppView::Reading;
            }
            (AppView::Wireless, Some(Button::Confirm)) => match self.sync_status {
                // NotConfigured starts too: with no stored or built-in
                // credentials the wifi task answers with the onboarding
                // portal instead of a station join.
                SyncStatus::NotConfigured | SyncStatus::Idle | SyncStatus::Error(_) => {
                    next.sync_status = SyncStatus::Starting;
                }
                // Confirm affirms the forget: the app shell deletes
                // /XTEINK/WIFI.BIN on this transition.
                SyncStatus::ForgetPending => {
                    next.wifi_ssid = [0; 32];
                    next.wifi_ssid_len = 0;
                    next.sync_status = SyncStatus::NotConfigured;
                }
                SyncStatus::CredentialsSaved | SyncStatus::Serving(_) | SyncStatus::HotspotUp => {
                    next.view = AppView::Home;
                    next.selection = 0;
                    next.sync_status = next.wireless_entry_status();
                }
                // An in-flight session ignores Confirm until it lands in
                // Serving, CredentialsSaved, or Error.
                _ => {}
            },
            (AppView::Wireless, Some(Button::Back)) => {
                // Back zooms out one level: a pending forget falls back to
                // the idle screen rather than leaving the view.
                if self.sync_status == SyncStatus::ForgetPending {
                    next.sync_status = SyncStatus::Idle;
                } else {
                    // Leaving after the radio started maps to
                    // SyncCommand::Exit in the app shell, which resets the
                    // device; the reducer still returns Home so the
                    // emulator stays navigable.
                    next.view = AppView::Home;
                    next.selection = 0;
                    next.sync_status = next.wireless_entry_status();
                }
            }
            (AppView::Wireless, Some(Button::Previous | Button::PagePrevious)) => {
                // The browse key doubles as "forget" while idle; the
                // destructive step still needs its Confirm.
                if self.sync_status == SyncStatus::Idle {
                    next.sync_status = SyncStatus::ForgetPending;
                }
            }
            (AppView::Wireless, Some(Button::Next | Button::PageNext)) => {
                // Direct hotspot transfer (travel / no-router mode) is offered
                // whenever the radio has not started yet.
                if matches!(
                    self.sync_status,
                    SyncStatus::NotConfigured | SyncStatus::Idle
                ) {
                    next.sync_status = SyncStatus::StartingHotspot;
                }
            }
            (AppView::Settings, Some(Button::Next | Button::PageNext)) => {
                next.selection = wrap_next(self.selection, SETTINGS_ITEMS as u16);
            }
            (AppView::Settings, Some(Button::Previous | Button::PagePrevious)) => {
                next.selection = wrap_prev(self.selection, SETTINGS_ITEMS as u16);
            }
            (AppView::Settings, Some(Button::Confirm)) => {
                if self.selection == FIRMWARE_UPDATE_ROW {
                    next.view = AppView::FirmwareUpdate;
                    next.selection = 0;
                    next.firmware_count = 0;
                    next.firmware_status = FirmwareUpdateStatus::Scanning;
                } else {
                    next = apply_setting(next);
                }
            }
            (AppView::Settings, Some(Button::Back)) => {
                next.view = AppView::Home;
                next.selection = 0;
            }
            (AppView::FirmwareUpdate, Some(Button::Next | Button::PageNext)) => {
                if self.firmware_status == FirmwareUpdateStatus::Ready {
                    next.selection = wrap_next(self.selection, self.firmware_count.max(1));
                }
            }
            (AppView::FirmwareUpdate, Some(Button::Previous | Button::PagePrevious)) => {
                if self.firmware_status == FirmwareUpdateStatus::Ready {
                    next.selection = wrap_prev(self.selection, self.firmware_count.max(1));
                }
            }
            (AppView::FirmwareUpdate, Some(Button::Confirm)) => match self.firmware_status {
                FirmwareUpdateStatus::Ready if self.firmware_count > 0 => {
                    next.firmware_status = FirmwareUpdateStatus::Confirming;
                }
                FirmwareUpdateStatus::Confirming => {
                    next.firmware_status = FirmwareUpdateStatus::Staging;
                }
                FirmwareUpdateStatus::Failed => {
                    next.firmware_status = FirmwareUpdateStatus::Scanning;
                }
                _ => {}
            },
            (AppView::FirmwareUpdate, Some(Button::Back)) => {
                if self.firmware_status == FirmwareUpdateStatus::Confirming {
                    next.firmware_status = FirmwareUpdateStatus::Ready;
                } else if self.firmware_status != FirmwareUpdateStatus::Staging {
                    next.view = AppView::Settings;
                    next.selection = FIRMWARE_UPDATE_ROW;
                }
            }
        }

        next
    }

    pub fn apply_library_event(mut self, ctx: ReducerContext, event: LibraryEvent) -> Self {
        match event {
            LibraryEvent::Scanned { count } => {
                self.library_count = count;
                // Boot points at the built-in demo book until the scan
                // proves the card has real books; the title page then
                // adopts the first catalog entry instead of the
                // placeholder. Saved progress (Restored) arrives after
                // and overrides this default, and a demo book that is
                // actually open stays put.
                if count > 0
                    && !ReaderSource::from_book_id(self.book_id).is_sd()
                    && !matches!(self.view, AppView::Reading | AppView::Chapters)
                {
                    self.book_id = ReaderSource::sd(0).book_id();
                    self.chapter = 0;
                    self.page = 0;
                    self.dirty = Rect::FULL;
                }
                if self.view == AppView::Library {
                    if count == 0 {
                        self.selection = 0;
                    } else if self.selection >= count {
                        self.selection = count - 1;
                    }
                    self.dirty = Rect::FULL;
                    if self.read_request_pending {
                        self.read_request_pending = false;
                    }
                }
            }
            LibraryEvent::BookPromoted { from, evicted_to } => {
                self.book_id = remap_promoted_book_id(self.book_id, from, evicted_to);
                if self.view == AppView::Library {
                    self.selection = remap_promoted_index(self.selection, from, evicted_to);
                    self.dirty = Rect::FULL;
                } else if self.view == AppView::Home {
                    self.dirty = Rect::FULL;
                }
            }
            LibraryEvent::Loaded {
                book_id,
                pages,
                chapters,
                current_chapter,
                chapter_pages,
            } => {
                if self.book_id == book_id {
                    self.sd_page_count = pages.max(1);
                    self.sd_complete = true;
                    self.pending_page = None;
                    self.sd_chapter_count = chapters.max(1);
                    self.sd_chapter_pages = chapter_pages;
                    self.page = self.page.min(self.sd_page_count.saturating_sub(1));
                    // The firmware owns the true current chapter over the whole
                    // book; adopt it so the cursor tracks past the cap that the
                    // page-turn recompute (sd_chapter_for_page) saturates at.
                    self.chapter = current_chapter;
                    self.dirty = Rect::FULL;
                }
            }
            LibraryEvent::PrefixLoaded {
                request_id: _,
                book_id,
                pages,
                chapters,
                current_chapter,
                chapter_pages,
                complete,
                page,
            } => {
                if self.book_id == book_id {
                    self.sd_page_count = pages.max(1);
                    self.sd_complete = complete;
                    self.sd_chapter_count = chapters.max(1);
                    self.sd_chapter_pages = chapter_pages;
                    let last_page = self.sd_page_count.saturating_sub(1);
                    if self.view == AppView::Reading {
                        let resolved = page.filter(|resolved| {
                            self.pending_page.is_none_or(|pending| {
                                *resolved == pending
                                    || (complete && *resolved == pending.min(last_page))
                            })
                        });
                        if let Some(resolved) = resolved {
                            self.page = resolved;
                            self.pending_page = None;
                            self.chapter = current_chapter;
                            self.selection = current_chapter;
                        } else if complete {
                            // EOF can arrive before a pending forward target exists.
                            self.page = self.pending_page.unwrap_or(self.page).min(last_page);
                            self.pending_page = None;
                            self.chapter = self.sd_chapter_for_page(self.page);
                            self.selection = self.chapter;
                        }
                    }
                    if complete {
                        self.page = self.page.min(last_page);
                    }
                    self.dirty = Rect::FULL;
                }
            }
            LibraryEvent::Prepared {
                book_id,
                pages,
                chapters,
                chapter_pages,
                complete,
                renumbered,
            } => {
                if self.book_id == book_id {
                    self.sd_page_count = pages.max(1);
                    self.sd_complete = complete;
                    self.sd_chapter_count = chapters.max(1);
                    self.sd_chapter_pages = chapter_pages;
                    if let Some((from, to)) = renumbered {
                        if self.page == from {
                            self.page = to;
                        }
                    }
                }
            }
            LibraryEvent::ReaderLoadFailed { book_id, .. } => {
                if self.book_id == book_id {
                    self.pending_page = None;
                    self.dirty = Rect::FULL;
                }
            }
            LibraryEvent::ChapterPage {
                book_id,
                chapter,
                page,
            } => {
                if self.book_id == book_id {
                    if let Some(slot) = self.sd_chapter_pages.get_mut(chapter as usize) {
                        *slot = page.min(u16::MAX as u32) as u16;
                    }
                    self.dirty = Rect::FULL;
                }
            }
            LibraryEvent::ChapterCursor {
                book_id,
                current_chapter,
                page,
            } => {
                if self.book_id == book_id && self.page == page {
                    // Adopt the firmware's uncapped chapter silently. The Reading
                    // view shows page-within-chapter, not the chapter itself, so no
                    // repaint is needed -- Home/sleep/Chapters and the persisted
                    // position pick up the corrected value when next used.
                    self.chapter = current_chapter;
                }
            }
            LibraryEvent::CustomFont { count } => {
                self.custom_font_count = count;
                if count == 0 {
                    self.custom_font_index = 0;
                    if self.font_family == FontFamily::Custom {
                        self.font_family = FontFamily::Literata;
                    }
                } else if self.custom_font_index >= count {
                    self.custom_font_index = 0;
                }
                self.dirty = Rect::FULL;
            }
            LibraryEvent::FirmwareFiles { count } => {
                self.firmware_count = count;
                // A scan can land after Back left the picker; the cursor then
                // belongs to another view (Settings) and must not move.
                if self.view == AppView::FirmwareUpdate {
                    self.selection = self.selection.min(count.saturating_sub(1));
                }
                self.firmware_status = if count == 0 {
                    FirmwareUpdateStatus::Empty
                } else {
                    FirmwareUpdateStatus::Ready
                };
                self.dirty = Rect::FULL;
            }
            LibraryEvent::FirmwareStageFailed => {
                self.firmware_status = FirmwareUpdateStatus::Failed;
                self.dirty = Rect::FULL;
            }
            LibraryEvent::Restored {
                book_id,
                chapter,
                page,
                page_count,
                reading_orientation,
                refresh_policy,
                font_size,
                line_spacing,
                font_weight,
                font_family,
                custom_font_index,
                front_buttons,
                alignment,
                margins,
            } => {
                self.book_id = book_id;
                self.chapter = chapter;
                self.page = page;
                self.pending_page = None;
                self.sd_complete = page_count > 0;
                // Give the Home progress bar a real denominator on wake, before
                // the book opens; the Loaded event refreshes it once read.
                if page_count > 0 {
                    self.sd_page_count = page_count;
                }
                if self.read_request_pending && ReaderSource::from_book_id(book_id).is_sd() {
                    // As Home's continue key: the page is drawn once the
                    // open resolves it.
                    self.view = AppView::Reading;
                    self.sd_complete = false;
                    self.selection = chapter;
                } else if self.view == AppView::Library {
                    let restored_index =
                        ReaderSource::from_book_id(book_id).sd_index().unwrap_or(0);
                    self.selection = restored_index.min(self.library_count.saturating_sub(1));
                } else if self.view == AppView::Chapters {
                    // Home/Settings keep their own key selection; only the
                    // chapter list tracks the restored chapter cursor.
                    self.selection = chapter;
                }
                self.read_request_pending = false;
                if let Some(orientation) = display_orientation_from_u8(reading_orientation) {
                    self.orientation = orientation;
                }
                if let Some(policy) = refresh_policy_from_u8(refresh_policy) {
                    self.refresh_policy = policy;
                }
                if let Some(size) = FontSize::from_u8(font_size) {
                    self.font_size = size;
                }
                if let Some(spacing) = LineSpacing::from_u8(line_spacing) {
                    self.line_spacing = spacing;
                }
                if let Some(weight) = FontWeight::from_u8(font_weight) {
                    self.font_weight = weight;
                }
                if let Some(family) = FontFamily::from_u8(font_family) {
                    if family == FontFamily::Custom && self.custom_font_count > 0 {
                        self.font_family = FontFamily::Custom;
                        self.custom_font_index = if custom_font_index < self.custom_font_count {
                            custom_font_index
                        } else {
                            0
                        };
                    } else if family == FontFamily::Custom {
                        self.font_family = FontFamily::Literata;
                        self.custom_font_index = 0;
                    } else {
                        self.font_family = family;
                        self.custom_font_index = 0;
                    }
                }
                if let Some(front) = front_buttons_from_u8(front_buttons) {
                    self.front_buttons = front;
                }
                if let Some(alignment) = Alignment::from_u8(alignment) {
                    self.alignment = alignment;
                }
                if let Some(margins) = Margins::from_u8(margins) {
                    self.margins = margins;
                }
                self.dirty = Rect::FULL;
            }
        }
        if self.view == AppView::Library {
            self.selection = self
                .selection
                .min(self.library_item_count(ctx).saturating_sub(1));
            self.dirty = Rect::FULL;
        }
        self
    }

    pub fn apply_sync_event(mut self, event: SyncEvent) -> Self {
        self.sync_status = match event {
            // The boot-time probe names the saved network without touching
            // the session; it only upgrades an untouched screen.
            SyncEvent::NetworkSaved(ssid) => {
                self.wifi_ssid = ssid.bytes;
                self.wifi_ssid_len = ssid.len;
                match self.sync_status {
                    SyncStatus::NotConfigured => SyncStatus::Idle,
                    status => status,
                }
            }
            SyncEvent::Connecting => SyncStatus::Connecting,
            SyncEvent::Connected(ip) => SyncStatus::Connected(ip),
            SyncEvent::PortalUp => SyncStatus::PortalUp,
            SyncEvent::HotspotUp => SyncStatus::HotspotUp,
            SyncEvent::Serving(ip) => SyncStatus::Serving(ip),
            SyncEvent::CredentialsSaved(ssid) => {
                self.wifi_ssid = ssid.bytes;
                self.wifi_ssid_len = ssid.len;
                SyncStatus::CredentialsSaved
            }
            SyncEvent::Failed(error) => SyncStatus::Error(error),
        };
        self.dirty = Rect::FULL;
        self
    }

    /// What the Wireless screen shows on entry, before any session: the
    /// connect offer when a network is saved, the set-up offer otherwise.
    pub fn wireless_entry_status(&self) -> SyncStatus {
        if self.wifi_network_saved() {
            SyncStatus::Idle
        } else {
            SyncStatus::NotConfigured
        }
    }

    pub fn render_request(self, kind: RenderKind) -> RenderRequest {
        RenderRequest {
            kind,
            view: self.view,
            page: self.page,
            page_count: if self.sd_complete {
                self.sd_page_count
            } else {
                0
            },
            chapter: self.chapter,
            selection: self.selection,
            book_id: self.book_id,
            orientation: self.orientation,
            front_buttons: self.front_buttons,
            refresh_policy: self.refresh_policy,
            font_size: self.font_size,
            line_spacing: self.line_spacing,
            font_weight: self.font_weight,
            font_family: self.font_family,
            custom_font_index: self.custom_font_index,
            alignment: self.alignment,
            margins: self.margins,
            last_button: self.last_button,
            aux_raw: self.aux_raw,
            nav_raw: self.nav_raw,
            page_raw: self.page_raw,
            battery_mv: self.battery_mv,
            battery_percent: self.battery_percent,
            library_count: self.library_count,
            firmware_count: self.firmware_count,
            firmware_status: self.firmware_status,
            sync_status: self.sync_status,
            wifi_ssid: self.wifi_ssid,
            wifi_ssid_len: self.wifi_ssid_len,
            dirty: self.dirty,
        }
    }

    /// What Next does while reading. A card book turns to the following
    /// page, or waits for preparation at the end of the prefix, or stays on
    /// the last page; the built-in book steps to its next chapter.
    fn turn_forward(mut self, ctx: ReducerContext) -> Self {
        if ReaderSource::from_book_id(self.book_id).is_sd() {
            if self.pending_page.is_some() {
                // Coalesce repeated turns while the same page is loading.
            } else if self.page.saturating_add(1) < self.sd_page_count {
                self.page = self.page.saturating_add(1);
            } else if !self.sd_complete {
                self.pending_page = Some(self.page.saturating_add(1));
            } else {
                self.page = self.sd_page_count.saturating_sub(1);
            }
            self.chapter = self.sd_chapter_for_page(self.page);
        } else {
            self.chapter = wrap_next(self.chapter, (ctx.builtin_chapter_count as u16).max(1));
            self.page = 0;
        }
        self.selection = self.chapter;
        self
    }

    /// The render a Next press would lead to from here: the following page
    /// of the card book being read, which the firmware renders once storage
    /// has confirmed it. Compare it with that render by
    /// [`RenderRequest::reading_page_key`]; the per-press fields differ.
    /// `None` outside Reading, for the built-in book, while a turn already
    /// waits for its page, on the last page, and at the end of a prefix
    /// still being prepared, where Next waits rather than turns.
    pub fn next_page_request(self, ctx: ReducerContext) -> Option<RenderRequest> {
        if self.view != AppView::Reading
            || !ReaderSource::from_book_id(self.book_id).is_sd()
            || self.pending_page.is_some()
        {
            return None;
        }
        let next = self.turn_forward(ctx);
        (next.pending_page.is_none() && next.page > self.page)
            .then(|| next.render_request(RenderKind::Page))
    }

    pub fn persisted(self) -> PersistedAppState {
        PersistedAppState {
            book_id: self.book_id,
            chapter: self.chapter,
            screen: self.page,
            shell_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
            reading_orientation: self.orientation as u8,
            refresh_policy: self.refresh_policy as u8,
            font_size: self.font_size as u8,
            line_spacing: self.line_spacing as u8,
            font_weight: self.font_weight as u8,
            font_family: self.font_family as u8,
            custom_font_index: self.custom_font_index,
            front_buttons: self.front_buttons as u8,
            alignment: self.alignment as u8,
            margins: self.margins as u8,
            source_hash: 0,
            source_size: 0,
        }
    }

    pub fn type_settings(self) -> TypeSettings {
        TypeSettings {
            size: self.font_size,
            spacing: self.line_spacing,
            weight: self.font_weight,
            family: self.font_family,
            alignment: self.alignment,
            margins: self.margins,
        }
    }

    pub fn library_item_count(self, ctx: ReducerContext) -> u16 {
        self.library_count.max(ctx.builtin_book_count as u16).max(1)
    }

    pub fn chapter_item_count(self, ctx: ReducerContext) -> u16 {
        if ReaderSource::from_book_id(self.book_id).is_sd() {
            self.sd_chapter_count.max(1)
        } else {
            u16::from(ctx.builtin_chapter_count.max(1))
        }
    }

    pub fn sd_chapter_for_page(self, page: u32) -> u16 {
        let mut selected = 0u16;
        let mut best_page = None;
        for index in 0..self.sd_chapter_count.min(MAX_SD_CHAPTERS as u16) {
            let start = self.sd_chapter_pages[index as usize];
            // Prefix TOCs can have unresolved entries before known chapters;
            // shared spines and unresolved links also make targets non-monotonic.
            if (!self.sd_complete && start == u16::MAX) || u32::from(start) > page {
                continue;
            }
            if best_page.is_none_or(|best| start > best) {
                best_page = Some(start);
                selected = index;
            }
        }
        selected
    }
}

/// Whether an orientation stands the panel's long axis upright. The two
/// portrait variants share one page geometry, so reading layout keys off
/// this rather than the exact variant.
pub fn is_portrait(orientation: DisplayOrientation) -> bool {
    matches!(
        orientation,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight
    )
}

pub fn display_orientation_from_u8(value: u8) -> Option<DisplayOrientation> {
    match value {
        0 => Some(DisplayOrientation::LandscapeButtonsBottom),
        1 => Some(DisplayOrientation::LandscapeButtonsTop),
        2 => Some(DisplayOrientation::PortraitButtonsLeft),
        3 => Some(DisplayOrientation::PortraitButtonsRight),
        _ => None,
    }
}

pub fn front_buttons_from_u8(value: u8) -> Option<FrontButtons> {
    match value {
        0 => Some(FrontButtons::PagesRight),
        1 => Some(FrontButtons::PagesLeft),
        _ => None,
    }
}

pub fn refresh_policy_from_u8(value: u8) -> Option<RefreshPolicy> {
    match value {
        0 => Some(RefreshPolicy::FastOnly),
        1 => Some(RefreshPolicy::FullOnWake),
        2 => Some(RefreshPolicy::FullEveryTen),
        _ => None,
    }
}

fn wrap_next(value: u16, len: u16) -> u16 {
    if value + 1 >= len {
        0
    } else {
        value + 1
    }
}

fn wrap_prev(value: u16, len: u16) -> u16 {
    if value == 0 {
        len - 1
    } else {
        value - 1
    }
}

fn home_action_for_button(button: Button) -> HomeAction {
    match button {
        // Home direct-maps the left-edge key column (top to bottom:
        // Back, Confirm, Previous, Next). Back zooms out of the book
        // onto the shelf; Confirm affirms continuing to read.
        Button::Back => HomeAction::Files,
        Button::Confirm => HomeAction::Read,
        Button::Previous | Button::PagePrevious => HomeAction::Wireless,
        Button::Next | Button::PageNext | Button::Power => HomeAction::Settings,
    }
}

fn apply_home_action(mut state: ReaderState, action: HomeAction) -> ReaderState {
    state.selection = 0;
    state.read_request_pending = false;
    state.pending_page = None;
    match action {
        HomeAction::Read => {
            if ReaderSource::from_book_id(state.book_id).is_sd() {
                state.view = AppView::Reading;
                state.sd_complete = false;
                state.selection = state.chapter;
            } else {
                // No card book is active: let the reader pick one, or see
                // that the card holds none.
                state.view = AppView::Library;
            }
        }
        HomeAction::Files => {
            state.view = AppView::Library;
        }
        HomeAction::Wireless => {
            state.view = AppView::Wireless;
            state.sync_status = state.wireless_entry_status();
        }
        HomeAction::Settings => {
            state.view = AppView::Settings;
        }
    }
    state
}

/// Positional button semantics: after the device rotates, the button
/// sitting where Back used to be still acts as Back. The 180-degree flip
/// reverses both the front column and the side pair. The quarter turn to
/// portrait keeps everything: the front column reads left-to-right along
/// the bottom bezel in its natural order, and the side pair stands on end
/// with the forward key already at its natural end (hardware-walked
/// July 9 2026 — a swap here came out inverted on the device).
/// `PagesLeft` exchanges the two front pairs whole (back/confirm with
/// previous/next) before the orientation map, so the swap is a fact about
/// the physical buttons rather than the current hold. The side page rail
/// is untouched.
fn swap_front_pairs(front_buttons: FrontButtons, button: Option<Button>) -> Option<Button> {
    if front_buttons == FrontButtons::PagesRight {
        return button;
    }
    Some(match button? {
        Button::Back => Button::Previous,
        Button::Confirm => Button::Next,
        Button::Previous => Button::Back,
        Button::Next => Button::Confirm,
        other => other,
    })
}

fn orient_button(orientation: DisplayOrientation, button: Option<Button>) -> Option<Button> {
    let button = button?;
    Some(match orientation {
        DisplayOrientation::LandscapeButtonsTop => match button {
            Button::Power => Button::Power,
            Button::Back => Button::Next,
            Button::Confirm => Button::Previous,
            Button::Previous => Button::Confirm,
            Button::Next => Button::Back,
            Button::PagePrevious => Button::PageNext,
            Button::PageNext => Button::PagePrevious,
        },
        _ => button,
    })
}

/// Settings rows, top to bottom: the type block first (typeface, then its
/// size, weight, spacing, and alignment — broadest choice to finest
/// adjustment), then the set-and-forget display rows.
fn apply_setting(mut state: ReaderState) -> ReaderState {
    match state.selection {
        0 => {
            let (family, index) = next_typeface(
                state.font_family,
                state.custom_font_index,
                state.custom_font_count,
            );
            state.font_family = family;
            state.custom_font_index = index;
        }
        1 => {
            state.font_size = match state.font_size {
                FontSize::Small => FontSize::Medium,
                FontSize::Medium => FontSize::Large,
                FontSize::Large => FontSize::Small,
            };
        }
        2 => {
            state.font_weight = match state.font_weight {
                FontWeight::Normal => FontWeight::Heavy,
                FontWeight::Heavy => FontWeight::Normal,
            };
        }
        3 => {
            state.line_spacing = match state.line_spacing {
                LineSpacing::Compact => LineSpacing::Normal,
                LineSpacing::Normal => LineSpacing::Relaxed,
                LineSpacing::Relaxed => LineSpacing::Compact,
            };
        }
        4 => {
            state.alignment = match state.alignment {
                Alignment::Justified => Alignment::Left,
                Alignment::Left => Alignment::Justified,
            };
        }
        5 => {
            state.margins = match state.margins {
                Margins::Narrow => Margins::Book,
                Margins::Book => Margins::Wide,
                Margins::Wide => Margins::Narrow,
            };
        }
        6 => {
            state.refresh_policy = match state.refresh_policy {
                RefreshPolicy::FastOnly => RefreshPolicy::FullOnWake,
                RefreshPolicy::FullOnWake => RefreshPolicy::FullEveryTen,
                RefreshPolicy::FullEveryTen => RefreshPolicy::FastOnly,
            };
        }
        7 => {
            // Three holds are offered: the two landscapes and the one
            // portrait (front buttons below the screen). The buttons-above
            // portrait variant stays in the enum for the persistence format
            // but has no use case, so the cycle skips it.
            state.orientation = match state.orientation {
                DisplayOrientation::LandscapeButtonsBottom => {
                    DisplayOrientation::LandscapeButtonsTop
                }
                DisplayOrientation::LandscapeButtonsTop => DisplayOrientation::PortraitButtonsLeft,
                _ => DisplayOrientation::LandscapeButtonsBottom,
            };
        }
        8 => {
            state.front_buttons = match state.front_buttons {
                FrontButtons::PagesRight => FrontButtons::PagesLeft,
                FrontButtons::PagesLeft => FrontButtons::PagesRight,
            };
        }
        _ => {}
    }
    state
}

fn next_typeface(family: FontFamily, custom_index: u8, custom_count: u8) -> (FontFamily, u8) {
    match family {
        FontFamily::Literata => (FontFamily::Merriweather, 0),
        FontFamily::Merriweather => {
            if custom_count > 0 {
                (FontFamily::Custom, 0)
            } else {
                (FontFamily::Literata, 0)
            }
        }
        FontFamily::Custom => {
            let next = custom_index.saturating_add(1);
            if next < custom_count {
                (FontFamily::Custom, next)
            } else {
                (FontFamily::Literata, 0)
            }
        }
    }
}

/// 1S Li-Po open-circuit voltage (mV) to state-of-charge (%) breakpoints for
/// low-drain e-reader discharge. Monotonic in both voltage and percentage:
/// flat plateau across 3.70–3.95 V and steeper knees above 4.05 V and below
/// 3.60 V.
const LIPO_OCV_POINTS: [(u16, u8); 14] = [
    (3300, 0),
    (3450, 3),
    (3550, 7),
    (3620, 12),
    (3680, 20),
    (3720, 30),
    (3760, 40),
    (3800, 50),
    (3840, 60),
    (3900, 70),
    (3970, 80),
    (4060, 90),
    (4130, 96),
    (4200, 100),
];

/// Estimate 1S Li-Po battery state of charge (`0..=100%`) from pack voltage in
/// millivolts via piecewise-linear interpolation over [`LIPO_OCV_POINTS`].
pub fn lipo_battery_percent(battery_mv: u16) -> u8 {
    if battery_mv <= LIPO_OCV_POINTS[0].0 {
        return 0;
    }
    let last = LIPO_OCV_POINTS[LIPO_OCV_POINTS.len() - 1];
    if battery_mv >= last.0 {
        return last.1;
    }
    for pair in LIPO_OCV_POINTS.windows(2) {
        let (v0, p0) = pair[0];
        let (v1, p1) = pair[1];
        if battery_mv <= v1 {
            let span_mv = u32::from(v1 - v0);
            let offset_mv = u32::from(battery_mv - v0);
            let span_pct = u32::from(p1 - p0);
            return p0 + ((offset_mv * span_pct + span_mv / 2) / span_mv) as u8;
        }
    }
    100
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: ReducerContext = ReducerContext::new(1, 3);

    fn press(state: ReaderState, button: Button) -> ReaderState {
        state.apply_input(CTX, InputEvent::button(button))
    }

    /// The title page with a book from the card active, as after a scan or
    /// a restore.
    fn card_book_state() -> ReaderState {
        let mut state = ReaderState::boot();
        state.library_count = 1;
        state.book_id = ReaderSource::sd(0).book_id();
        state
    }

    #[test]
    fn home_navigation_opens_primary_views() {
        assert_eq!(
            press(card_book_state(), Button::Confirm).view,
            AppView::Reading
        );
        assert_eq!(
            press(ReaderState::boot(), Button::Back).view,
            AppView::Library
        );
        assert_eq!(
            press(ReaderState::boot(), Button::Previous).view,
            AppView::Wireless
        );
        assert_eq!(
            press(ReaderState::boot(), Button::Next).view,
            AppView::Settings
        );
    }

    fn with_saved_network(state: ReaderState) -> ReaderState {
        state.apply_sync_event(SyncEvent::NetworkSaved(
            WifiSsid::new("latent.space").unwrap(),
        ))
    }

    #[test]
    fn wireless_without_saved_network_starts_the_portal_flow() {
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.view, AppView::Wireless);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::Starting);
        let state = state.apply_sync_event(SyncEvent::PortalUp);
        assert_eq!(state.sync_status, SyncStatus::PortalUp);
        // Confirm is inert while the portal serves.
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::PortalUp);
        let state = state.apply_sync_event(SyncEvent::CredentialsSaved(
            WifiSsid::new("latent.space").unwrap(),
        ));
        assert_eq!(state.sync_status, SyncStatus::CredentialsSaved);
        // The portal's capture names the network for the rest of the boot.
        assert_eq!(state.wifi_ssid(), "latent.space");
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Home);
    }

    #[test]
    fn sync_serving_state_follows_connect_and_back_exits() {
        let state = with_saved_network(ReaderState::boot());
        let state = press(press(state, Button::Previous), Button::Confirm)
            .apply_sync_event(SyncEvent::Connected([192, 168, 0, 233]))
            .apply_sync_event(SyncEvent::Serving([192, 168, 0, 233]));
        assert_eq!(state.sync_status, SyncStatus::Serving([192, 168, 0, 233]));
        // The screen labels Confirm "done" while serving, so it must exit
        // exactly like Back does (the wifi task defers the reset past any
        // in-flight transfer either way).
        let confirmed = press(state, Button::Confirm);
        assert_eq!(confirmed.view, AppView::Home);
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
    }

    #[test]
    fn boot_network_probe_names_the_saved_network() {
        let state = with_saved_network(ReaderState::boot());
        assert_eq!(state.wifi_ssid(), "latent.space");
        let state = press(state, Button::Previous);
        assert_eq!(state.view, AppView::Wireless);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn boot_network_probe_upgrades_an_open_wireless_screen() {
        // The probe races screen entry only when the user opens Wireless
        // within the first seconds of boot; the screen upgrades in place.
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = with_saved_network(state);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn forget_needs_its_confirm_and_clears_the_network() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        let state = press(state, Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::ForgetPending);
        // Back cancels without leaving the screen or the network.
        let cancelled = press(state, Button::Back);
        assert_eq!(cancelled.view, AppView::Wireless);
        assert_eq!(cancelled.sync_status, SyncStatus::Idle);
        assert!(cancelled.wifi_network_saved());
        // Confirm forgets: the screen falls back to the set-up offer.
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Wireless);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        assert!(!state.wifi_network_saved());
    }

    #[test]
    fn forget_is_unreachable_without_a_saved_network() {
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = press(state, Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
    }

    #[test]
    fn wifi_credentials_round_trip_strs() {
        let creds = WifiCredentials::from_strs("latent.space", "a&b c/9").unwrap();
        assert_eq!(creds.ssid(), "latent.space");
        assert_eq!(creds.password(), "a&b c/9");
        assert!(WifiCredentials::from_strs("", "x").is_none());
        assert!(WifiCredentials::from_strs("123456789012345678901234567890123", "x").is_none());
    }

    #[test]
    fn sync_with_saved_network_starts_on_confirm_and_tracks_events() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::Idle);
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::Starting);

        let state = state.apply_sync_event(SyncEvent::Connecting);
        assert_eq!(state.sync_status, SyncStatus::Connecting);
        // In-flight Confirm presses are ignored.
        let held = press(state, Button::Confirm);
        assert_eq!(held.sync_status, SyncStatus::Connecting);
        let state = state.apply_sync_event(SyncEvent::Connected([192, 168, 1, 23]));
        assert_eq!(state.sync_status, SyncStatus::Connected([192, 168, 1, 23]));
        let state = state.apply_sync_event(SyncEvent::Serving([192, 168, 1, 23]));

        // The done press returns Home with the entry status restored.
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Home);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn sync_error_can_be_retried_with_confirm() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        let state =
            press(state, Button::Confirm).apply_sync_event(SyncEvent::Failed(SyncError::Join));
        assert_eq!(state.sync_status, SyncStatus::Error(SyncError::Join));
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::Starting);
    }

    #[test]
    fn sync_back_returns_home_and_resets_status() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        let state = press(state, Button::Confirm).apply_sync_event(SyncEvent::Connecting);
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn direct_hotspot_starts_from_idle_and_not_configured_and_done_exits() {
        // With a saved network (traveling away from home Wi-Fi):
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::Idle);
        let state = press(state, Button::Next);
        assert_eq!(state.sync_status, SyncStatus::StartingHotspot);
        let state = state.apply_sync_event(SyncEvent::HotspotUp);
        assert_eq!(state.sync_status, SyncStatus::HotspotUp);
        // Confirm ("done") exits to Home and preserves the saved network.
        let done = press(state, Button::Confirm);
        assert_eq!(done.view, AppView::Home);
        assert_eq!(done.sync_status, SyncStatus::Idle);
        assert!(done.wifi_network_saved());

        // Without any saved network:
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = press(state, Button::Next);
        assert_eq!(state.sync_status, SyncStatus::StartingHotspot);
        let state = state.apply_sync_event(SyncEvent::HotspotUp);
        assert_eq!(state.sync_status, SyncStatus::HotspotUp);
        let back = press(state, Button::Back);
        assert_eq!(back.view, AppView::Home);
        assert_eq!(back.sync_status, SyncStatus::NotConfigured);

        // Next is ignored while ForgetPending or already in-flight.
        let pending = press(
            press(with_saved_network(ReaderState::boot()), Button::Previous),
            Button::Previous,
        );
        assert_eq!(pending.sync_status, SyncStatus::ForgetPending);
        assert_eq!(
            press(pending, Button::Next).sync_status,
            SyncStatus::ForgetPending
        );
    }

    #[test]
    fn reader_source_maps_sd_catalog_indices_to_book_ids() {
        assert_eq!(
            ReaderSource::from_book_id(1),
            ReaderSource::BuiltIn { book_id: 1 }
        );
        assert_eq!(ReaderSource::sd(0).book_id(), 2);
        assert_eq!(ReaderSource::sd(7).book_id(), 9);
        assert_eq!(ReaderSource::from_book_id(9).sd_index(), Some(7));
    }

    #[test]
    fn library_open_key_opens_sd_book() {
        let state = press(ReaderState::boot(), Button::Back)
            .apply_library_event(CTX, LibraryEvent::Scanned { count: 2 });
        let state = press(press(state, Button::Next), Button::Confirm);
        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.book_id, 3);
    }

    #[test]
    fn library_back_key_returns_home_without_opening() {
        let state = press(ReaderState::boot(), Button::Back)
            .apply_library_event(CTX, LibraryEvent::Scanned { count: 2 });
        let state = press(press(state, Button::Next), Button::Back);
        assert_eq!(state.view, AppView::Home);
        // Browsing did not open anything: the active book is still the
        // scan-time default (first catalog entry), not the browsed row.
        assert_eq!(state.book_id, ReaderSource::sd(0).book_id());
    }

    #[test]
    fn progressive_reader_events_carry_the_request_generation() {
        let ready = LibraryEvent::PrefixLoaded {
            request_id: 17,
            book_id: ReaderSource::sd(0).book_id(),
            pages: 4,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            complete: false,
            page: Some(3),
        };
        assert_eq!(ready.reader_request_id(), Some(17));
        let failed = LibraryEvent::ReaderLoadFailed {
            request_id: 18,
            book_id: ReaderSource::sd(0).book_id(),
        };
        assert_eq!(failed.reader_request_id(), Some(18));
        assert_eq!(LibraryEvent::Scanned { count: 2 }.reader_request_id(), None);
        assert_eq!(
            LibraryEvent::Loaded {
                book_id: ReaderSource::sd(0).book_id(),
                pages: 4,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
            }
            .reader_request_id(),
            None
        );
    }

    #[test]
    fn prefix_end_queues_one_turn_without_changing_displayed_page() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.sd_page_count = 4;
        state.sd_complete = false;
        let waiting = press(state, Button::Next);
        assert_eq!(waiting.page, 3);
        assert_eq!(waiting.pending_page, Some(4));
        let waiting = press(waiting, Button::PageNext);
        assert_eq!(waiting.page, 3);
        assert_eq!(waiting.pending_page, Some(4));
        assert_eq!(waiting.render_request(RenderKind::Page).page_count, 0);

        let progress = prefix_event(waiting, 8, false, None);
        assert_eq!(progress.page, 3);
        assert_eq!(progress.pending_page, Some(4));
        assert_eq!(press(progress, Button::Next).page, 3);
        let ready = prefix_event(progress, 8, false, Some(4));
        assert_eq!(ready.page, 4);
        assert_eq!(ready.pending_page, None);
        assert_eq!(press(ready, Button::Next).page, 5);
    }

    fn prefix_event(
        state: ReaderState,
        pages: u32,
        complete: bool,
        page: Option<u32>,
    ) -> ReaderState {
        state.apply_library_event(
            CTX,
            LibraryEvent::PrefixLoaded {
                request_id: 1,
                book_id: state.book_id,
                pages,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                complete,
                page,
            },
        )
    }

    #[test]
    fn idle_preparation_grows_the_book_without_moving_the_reader() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.sd_page_count = 4;
        state.sd_complete = false;
        let prepared = |state: ReaderState, book_id, pages, complete| {
            state.apply_library_event(
                CTX,
                LibraryEvent::Prepared {
                    book_id,
                    pages,
                    chapters: 2,
                    chapter_pages: [0; MAX_SD_CHAPTERS],
                    complete,
                    renumbered: None,
                },
            )
        };
        let grown = prepared(state, state.book_id, 9, false);
        assert_eq!(grown.page, 3);
        assert_eq!(grown.dirty, state.dirty);
        assert_eq!(grown.sd_chapter_count, 2);
        // The next turn is now inside the prefix: no pending load.
        let turned = press(grown, Button::Next);
        assert_eq!((turned.page, turned.pending_page), (4, None));
        let done = prepared(grown, state.book_id, 20, true);
        assert_eq!(done.render_request(RenderKind::Page).page_count, 20);
        // Another book's preparation leaves this one alone.
        let other = prepared(state, ReaderSource::sd(1).book_id(), 20, true);
        assert_eq!((other.sd_page_count, other.sd_complete), (4, false));
        let mut ahead = state;
        ahead.page = 49_160;
        let renumbered = |state: ReaderState, from| {
            state.apply_library_event(
                CTX,
                LibraryEvent::Prepared {
                    book_id: state.book_id,
                    pages: 300,
                    chapters: 2,
                    chapter_pages: [0; MAX_SD_CHAPTERS],
                    complete: false,
                    renumbered: Some((from, 212)),
                },
            )
        };
        // The page on screen takes its real number; a reader who already
        // moved on keeps theirs (the next reply renumbers it).
        assert_eq!(renumbered(ahead, 49_160).page, 212);
        assert_eq!(renumbered(ahead, 49_159).page, 49_160);
        assert_eq!(
            LibraryEvent::Prepared {
                book_id: state.book_id,
                pages: 9,
                chapters: 2,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                complete: false,
                renumbered: None,
            }
            .reader_request_id(),
            None
        );
    }

    #[test]
    fn incomplete_prefix_preserves_a_distant_resume_target() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 250;
        let state = prefix_event(state, 12, false, None);
        assert_eq!(state.page, 250);
        assert_eq!(state.sd_page_count, 12);
        assert!(!state.sd_complete);
        let state = prefix_event(state, 300, false, Some(250));
        assert_eq!(state.page, 250);
    }

    #[test]
    fn prefix_eof_resolves_pending_turn_and_exposes_book_total() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.pending_page = Some(4);
        state.sd_complete = false;
        for resolved_page in [None, Some(3)] {
            let complete = prefix_event(state, 4, true, resolved_page);
            assert_eq!(complete.page, 3);
            assert_eq!(complete.pending_page, None);
            assert!(complete.sd_complete);
            assert_eq!(complete.render_request(RenderKind::Page).page_count, 4);
            assert_eq!(press(complete, Button::Next).page, 3);
        }
        state.page = 250;
        state.pending_page = None;
        assert_eq!(prefix_event(state, 4, true, Some(3)).page, 3);
    }

    #[test]
    fn unrelated_prefix_page_does_not_consume_pending_turn() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.pending_page = Some(4);
        let state = prefix_event(state, 8, false, Some(2));
        assert_eq!(state.page, 3);
        assert_eq!(state.pending_page, Some(4));
        let other_book = state.apply_library_event(
            CTX,
            LibraryEvent::PrefixLoaded {
                request_id: 1,
                book_id: ReaderSource::sd(1).book_id(),
                pages: 100,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                complete: true,
                page: Some(20),
            },
        );
        assert_eq!(other_book.page, 3);
        assert_eq!(other_book.sd_page_count, 8);
        assert_eq!(other_book.pending_page, Some(4));
    }

    #[test]
    fn previous_back_and_chapter_overview_cancel_pending_turn() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.pending_page = Some(4);
        let previous = press(state, Button::Previous);
        assert_eq!(previous.page, 2);
        assert_eq!(previous.pending_page, None);
        let home = press(state, Button::Back);
        assert_eq!(home.view, AppView::Home);
        assert_eq!(home.pending_page, None);
        assert_eq!(prefix_event(home, 8, false, Some(4)).page, 3);
        let chapters = press(state, Button::Confirm);
        assert_eq!(chapters.view, AppView::Chapters);
        assert_eq!(chapters.pending_page, None);
    }

    #[test]
    fn selecting_book_starts_with_unknown_total_and_no_pending_turn() {
        let mut state = ReaderState::boot();
        state.view = AppView::Library;
        state.library_count = 2;
        state.selection = 1;
        state.pending_page = Some(20);
        let state = press(state, Button::Confirm);
        assert_eq!(state.book_id, ReaderSource::sd(1).book_id());
        assert_eq!(state.page, 0);
        assert!(!state.sd_complete);
        assert_eq!(state.pending_page, None);
    }

    #[test]
    fn legacy_loaded_keeps_complete_book_semantics() {
        let mut state = ReaderState::boot();
        state.page = 30;
        state.pending_page = Some(31);
        state.sd_complete = false;
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Loaded {
                book_id: state.book_id,
                pages: 10,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
            },
        );
        assert!(state.sd_complete);
        assert_eq!(state.pending_page, None);
        assert_eq!(state.page, 9);
    }

    #[test]
    fn failed_prefix_extension_preserves_position_and_allows_retry() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.sd_page_count = 4;
        state.sd_complete = false;
        let pending = press(state, Button::Next);
        assert_eq!(pending.pending_page, Some(4));
        let unrelated = pending.apply_library_event(
            CTX,
            LibraryEvent::ReaderLoadFailed {
                request_id: 1,
                book_id: ReaderSource::sd(1).book_id(),
            },
        );
        assert_eq!(unrelated.pending_page, Some(4));
        let failed = pending.apply_library_event(
            CTX,
            LibraryEvent::ReaderLoadFailed {
                request_id: 1,
                book_id: state.book_id,
            },
        );
        assert_eq!(failed.pending_page, None);
        assert_eq!(failed.page, 3);
        assert_eq!(failed.sd_page_count, 4);
        assert!(!failed.sd_complete);
        assert_eq!(press(failed, Button::Next).pending_page, Some(4));
    }

    #[test]
    fn reading_next_previous_bounds_sd_pages() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = 2;
        state.sd_page_count = 2;
        assert_eq!(press(state, Button::Next).page, 1);
        assert_eq!(press(press(state, Button::Next), Button::Next).page, 1);
        assert_eq!(press(press(state, Button::Next), Button::Previous).page, 0);
    }

    #[test]
    fn chapter_selection_changes_reading_chapter() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = 1;
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Chapters);
        let state = press(press(state, Button::Next), Button::Confirm);
        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.chapter, 1);
    }

    #[test]
    fn chapter_jump_past_the_resident_map_does_not_land_on_page_zero() {
        let mut state = ReaderState::boot();
        state.view = AppView::Chapters;
        state.book_id = ReaderSource::sd(0).book_id();
        state.chapter = 5;
        state.page = 400;
        state.sd_page_count = 3000;
        state.sd_complete = true;
        state.sd_chapter_count = 200;
        state.selection = 150;
        let jumping = press(state, Button::Confirm);
        assert_eq!(jumping.view, AppView::Reading);
        assert_eq!(
            (jumping.chapter, jumping.page),
            (5, 400),
            "position holds until storage resolves the jump"
        );
        assert_eq!(jumping.selection, 150);
        assert_eq!(jumping.persisted().screen, 400);
    }

    #[test]
    fn chapter_cursor_for_another_page_is_ignored() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 459;
        state.chapter = 12;
        // Computed for the provisional page 0 drawn before the resume landed.
        let stale = state.apply_library_event(
            CTX,
            LibraryEvent::ChapterCursor {
                book_id: state.book_id,
                current_chapter: 0,
                page: 0,
            },
        );
        assert_eq!(stale.chapter, 12);
        let current = state.apply_library_event(
            CTX,
            LibraryEvent::ChapterCursor {
                book_id: state.book_id,
                current_chapter: 13,
                page: 459,
            },
        );
        assert_eq!(current.chapter, 13);
    }

    #[test]
    fn late_firmware_scan_does_not_move_the_settings_cursor() {
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        state.selection = FIRMWARE_UPDATE_ROW;
        state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::FirmwareUpdate);
        state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Settings);
        let cursor = state.selection;
        state = state.apply_library_event(CTX, LibraryEvent::FirmwareFiles { count: 2 });
        assert_eq!(state.selection, cursor);
    }

    #[test]
    fn unknown_chapter_jump_keeps_page_until_the_prefix_resolves_it() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 3;
        state.sd_page_count = 4;
        state.sd_complete = false;
        state.sd_chapter_count = 2;
        state.sd_chapter_pages[1] = u16::MAX;
        let chapters = press(press(state, Button::Confirm), Button::Next);
        let jumping = press(chapters, Button::Confirm);
        assert_eq!(jumping.view, AppView::Reading);
        assert_eq!(jumping.chapter, 0);
        assert_eq!(
            jumping.selection, 1,
            "selection carries the unresolved jump target"
        );
        assert_eq!(jumping.page, 3);
        assert_eq!(jumping.persisted().screen, 3);
        assert_eq!(jumping.persisted().chapter, 0);
        let cancelled = press(jumping, Button::Back);
        assert_eq!(
            (cancelled.view, cancelled.chapter, cancelled.page),
            (AppView::Home, 0, 3)
        );
        assert_eq!(cancelled.persisted().chapter, 0);
        let sleeping = press(jumping, Button::Power);
        assert_eq!(
            (sleeping.persisted().chapter, sleeping.persisted().screen),
            (0, 3)
        );
        let backed_out = press(chapters, Button::Back);
        assert_eq!(
            (backed_out.chapter, backed_out.selection, backed_out.page),
            (0, 0, 3)
        );
        let resolved = jumping.apply_library_event(
            CTX,
            LibraryEvent::PrefixLoaded {
                request_id: 1,
                book_id: state.book_id,
                pages: 31,
                chapters: 2,
                current_chapter: 1,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                complete: false,
                page: Some(30),
            },
        );
        assert_eq!(resolved.page, 30);
        assert_eq!(resolved.chapter, 1);
    }

    #[test]
    fn prefix_chapter_cursor_skips_unresolved_entries_and_shared_spines() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_complete = false;
        state.sd_page_count = 407;
        state.sd_chapter_count = 6;
        state.sd_chapter_pages[..6].copy_from_slice(&[u16::MAX, 0, 280, 280, 0, u16::MAX]);
        state.page = 302;
        state.chapter = 2;
        let next = press(state, Button::Next);
        assert_eq!((next.page, next.chapter), (303, 2));
        let previous = press(next, Button::Previous);
        assert_eq!((previous.page, previous.chapter), (302, 2));
        assert_eq!(state.sd_chapter_for_page(u32::MAX), 2);
    }

    #[test]
    fn sd_chapter_selection_uses_toc_page_target() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 40;
        state.sd_chapter_count = 3;
        state.sd_chapter_pages[0] = 0;
        state.sd_chapter_pages[1] = 12;
        state.sd_chapter_pages[2] = 24;

        let state = press(state, Button::Confirm);
        let state = press(press(state, Button::Next), Button::Confirm);

        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.chapter, 1);
        assert_eq!(state.page, 12);
    }

    #[test]
    fn long_toc_selection_keeps_u16_indices() {
        let ctx = ReducerContext::new(1, 1);
        for chapter_count in [255u16, 256, 257, 322] {
            let mut state = ReaderState::boot();
            state.book_id = ReaderSource::sd(0).book_id();
            state.view = AppView::Chapters;
            state.sd_chapter_count = chapter_count;
            state.selection = chapter_count - 1;
            let state = press(state, Button::Confirm);
            // Past the resident page map the jump target travels in
            // `selection` (a u16) until storage resolves its page.
            assert_eq!(state.selection, chapter_count - 1);
            assert_eq!(state.chapter_item_count(ctx), chapter_count);
        }
    }

    #[test]
    fn sd_page_navigation_tracks_chapter_without_wrapping_pages() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 11;
        state.sd_page_count = 40;
        state.sd_chapter_count = 3;
        state.sd_chapter_pages[0] = 0;
        state.sd_chapter_pages[1] = 12;
        state.sd_chapter_pages[2] = 24;

        let state = press(state, Button::Next);

        assert_eq!(state.page, 12);
        assert_eq!(state.chapter, 1);
    }

    #[test]
    fn sd_page_navigation_tracks_chapters_past_first_screen() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 400;
        state.sd_chapter_count = 40;
        for index in 0..40 {
            state.sd_chapter_pages[index] = (index as u16) * 10;
        }
        state.page = 249;
        state.chapter = 23;

        let state = press(state, Button::Next);

        assert_eq!(state.page, 250);
        assert_eq!(state.chapter, 25);
        assert_eq!(state.selection, 25);
    }

    #[test]
    fn catalog_scan_does_not_auto_open_from_files() {
        let state = press(ReaderState::boot(), Button::Back);
        assert_eq!(state.view, AppView::Library);
        assert!(!state.read_request_pending);

        let state = state.apply_library_event(CTX, LibraryEvent::Scanned { count: 2 });
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.library_count, 2);
        assert!(!state.read_request_pending);
    }

    #[test]
    fn scan_defaults_home_to_first_sd_book_until_restore() {
        let state = ReaderState::boot();
        assert_eq!(state.book_id, 1);

        let state = state.apply_library_event(CTX, LibraryEvent::Scanned { count: 3 });
        assert_eq!(state.book_id, ReaderSource::sd(0).book_id());
        assert_eq!(state.chapter, 0);
        assert_eq!(state.page, 0);

        // Saved progress arriving after the scan wins over the default.
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(2).book_id(),
                chapter: 4,
                page: 12,
                page_count: 0,
                reading_orientation: DisplayOrientation::LandscapeButtonsBottom as u8,
                refresh_policy: RefreshPolicy::FullOnWake as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                custom_font_index: 0,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                margins: 0,
            },
        );
        assert_eq!(state.book_id, ReaderSource::sd(2).book_id());

        // A later rescan must not yank the restored book back.
        let state = state.apply_library_event(CTX, LibraryEvent::Scanned { count: 3 });
        assert_eq!(state.book_id, ReaderSource::sd(2).book_id());
    }

    #[test]
    fn scan_keeps_an_open_builtin_book() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        let state = state.apply_library_event(CTX, LibraryEvent::Scanned { count: 3 });
        assert_eq!(state.book_id, 1);
    }

    #[test]
    fn a_wake_into_reading_opens_the_restored_book_as_continue_would() {
        let restored = LibraryEvent::Restored {
            book_id: ReaderSource::sd(1).book_id(),
            chapter: 9,
            page: 70,
            page_count: 300,
            reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
            refresh_policy: RefreshPolicy::FastOnly as u8,
            font_size: FontSize::Medium as u8,
            line_spacing: LineSpacing::Normal as u8,
            font_weight: FontWeight::Normal as u8,
            font_family: FontFamily::Literata as u8,
            custom_font_index: 0,
            front_buttons: FrontButtons::PagesRight as u8,
            alignment: 0,
            margins: 0,
        };
        let woken = ReaderState::boot_into_reading().apply_library_event(CTX, restored);
        assert_eq!(woken.view, AppView::Reading);
        assert!(!woken.read_request_pending);

        let home = ReaderState::boot().apply_library_event(CTX, restored);
        assert_eq!(home.view, AppView::Home);
        let mut continued = apply_home_action(home, HomeAction::Read);
        continued.dirty = woken.dirty;
        assert!(continued == woken);

        // A key pressed on Home before the position arrives takes over.
        let state = press(ReaderState::boot_into_reading(), Button::Back);
        assert!(!state.read_request_pending);

        // With no card book to open, the wake lands on Home.
        let builtin = ReaderState::boot_into_reading().apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: 1,
                chapter: 0,
                page: 0,
                page_count: 0,
                reading_orientation: 0,
                refresh_policy: 0,
                font_size: 0,
                line_spacing: 0,
                font_weight: 0,
                font_family: 0,
                custom_font_index: 0,
                front_buttons: 0,
                alignment: 0,
                margins: 0,
            },
        );
        assert_eq!(builtin.view, AppView::Home);
    }

    #[test]
    fn restore_keeps_home_key_selection() {
        let state = ReaderState::boot();
        let home_selection = state.selection;
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(1).book_id(),
                chapter: 9,
                page: 70,
                page_count: 0,
                reading_orientation: DisplayOrientation::LandscapeButtonsBottom as u8,
                refresh_policy: RefreshPolicy::FullOnWake as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                custom_font_index: 0,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                margins: 0,
            },
        );
        assert_eq!(state.selection, home_selection);
        assert_eq!(state.chapter, 9);
        assert_eq!(state.page, 70);
    }

    #[test]
    fn library_open_before_scan_stays_in_files() {
        let state = press(ReaderState::boot(), Button::Back);
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.book_id, 1);

        let state = state.apply_library_event(CTX, LibraryEvent::Scanned { count: 2 });
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.library_count, 2);
    }

    #[test]
    fn settings_change_key_cycles_refresh_policy() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state.selection = 6;
        let state = press(state, Button::Confirm);
        assert_eq!(state.refresh_policy, RefreshPolicy::FullOnWake);
        let state = press(state, Button::Confirm);
        assert_eq!(state.refresh_policy, RefreshPolicy::FullEveryTen);
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
    }

    #[test]
    fn settings_change_key_cycles_the_type_rows() {
        let state = press(ReaderState::boot(), Button::Next);
        assert_eq!(state.selection, 0);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Merriweather);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Literata);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 1);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_size, FontSize::Large);
        let state = press(press(state, Button::Confirm), Button::Confirm);
        assert_eq!(state.font_size, FontSize::Medium);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 2);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_weight, FontWeight::Heavy);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_weight, FontWeight::Normal);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 3);
        let state = press(state, Button::Confirm);
        assert_eq!(state.line_spacing, LineSpacing::Relaxed);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 4);
        let state = press(state, Button::Confirm);
        assert_eq!(state.alignment, Alignment::Left);
        assert_eq!(state.type_settings().alignment, Alignment::Left);
        let state = press(state, Button::Confirm);
        assert_eq!(state.alignment, Alignment::Justified);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 5);
        assert_eq!(state.margins, Margins::Narrow);
        let state = press(state, Button::Confirm);
        assert_eq!(state.margins, Margins::Book);
        assert_eq!(state.type_settings().margins, Margins::Book);
        let state = press(state, Button::Confirm);
        assert_eq!(state.margins, Margins::Wide);
        let state = press(state, Button::Confirm);
        assert_eq!(state.margins, Margins::Narrow);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 6);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 7);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 8);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, FIRMWARE_UPDATE_ROW);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 0, "selection wraps after the last row");
    }

    #[test]
    fn settings_change_key_toggles_front_buttons() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state.selection = 8;

        let state = press(state, Button::Confirm);
        assert_eq!(state.front_buttons, FrontButtons::PagesLeft);

        // With the pairs swapped, the physical Next key (second key of the
        // pair now holding back/confirm) carries Confirm's change action,
        // and toggles the setting back.
        let state = press(state, Button::Next);
        assert_eq!(state.front_buttons, FrontButtons::PagesRight);
    }

    #[test]
    fn pages_left_swaps_the_front_pairs_whole() {
        let mut state = ReaderState::boot();
        state.front_buttons = FrontButtons::PagesLeft;
        state.view = AppView::Reading;

        // Reading: the physical back/confirm pair now turns pages (order
        // kept within the pair), and the old page pair carries back/confirm.
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 10;
        state.page = 5;
        assert_eq!(press(state, Button::Back).page, 4);
        assert_eq!(press(state, Button::Confirm).page, 6);
        assert_eq!(press(state, Button::Previous).view, AppView::Home);
        assert_eq!(press(state, Button::Next).view, AppView::Chapters);

        // The side page rail is untouched.
        assert_eq!(press(state, Button::PageNext).page, 6);
    }

    #[test]
    fn continue_without_a_card_book_opens_the_library() {
        // An empty card has nothing to continue; the Library says so.
        let state = press(ReaderState::boot(), Button::Confirm);
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.book_id, 1);

        // Books on the card but none active yet: pick one.
        let mut state = ReaderState::boot();
        state.library_count = 3;
        assert_eq!(press(state, Button::Confirm).view, AppView::Library);
    }

    #[test]
    fn home_ignores_the_front_pair_swap() {
        // Home is positional: the same physical key opens the same view
        // whether or not the pairs are swapped, so the title page reads
        // identically for every user.
        let mut state = card_book_state();
        state.front_buttons = FrontButtons::PagesLeft;

        assert_eq!(press(state, Button::Back).view, AppView::Library);
        assert_eq!(press(state, Button::Confirm).view, AppView::Reading);
        assert_eq!(press(state, Button::Previous).view, AppView::Wireless);
        assert_eq!(press(state, Button::Next).view, AppView::Settings);
    }

    #[test]
    fn settings_change_key_cycles_the_three_offered_orientations() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state.selection = 7;

        let state = press(state, Button::Confirm);
        assert_eq!(state.orientation, DisplayOrientation::LandscapeButtonsTop);

        // Rotated 180 degrees, the physical Previous key sits where Confirm
        // was, so it carries the change action.
        let state = press(state, Button::Previous);
        assert_eq!(state.orientation, DisplayOrientation::PortraitButtonsLeft);

        // Portrait keeps the front column's order: Confirm stays Confirm,
        // and the cycle wraps back to the default hold (skipping the
        // unoffered buttons-above portrait).
        let state = press(state, Button::Confirm);
        assert_eq!(
            state.orientation,
            DisplayOrientation::LandscapeButtonsBottom
        );
    }

    #[test]
    fn portrait_keeps_all_physical_buttons() {
        let mut state = card_book_state();
        state.orientation = DisplayOrientation::PortraitButtonsLeft;

        assert_eq!(press(state, Button::Back).view, AppView::Library);
        assert_eq!(press(state, Button::Confirm).view, AppView::Reading);

        // The side pair keeps its physical sense: the hardware walk showed
        // the forward key already lands at its natural end in portrait.
        let mut library = press(state, Button::Back);
        library.library_count = 3;
        let next = press(library, Button::PageNext);
        assert_eq!(next.selection, 1);
        let previous = press(next, Button::PagePrevious);
        assert_eq!(previous.selection, 0);
    }

    #[test]
    fn landscape_top_rotates_front_button_mapping() {
        let mut state = card_book_state();
        state.orientation = DisplayOrientation::LandscapeButtonsTop;

        assert_eq!(press(state, Button::Back).view, AppView::Settings);
        assert_eq!(press(state, Button::Confirm).view, AppView::Wireless);
        assert_eq!(press(state, Button::Previous).view, AppView::Reading);
        assert_eq!(press(state, Button::Next).view, AppView::Library);
    }

    #[test]
    fn landscape_top_swaps_page_buttons() {
        let mut state = press(ReaderState::boot(), Button::Back);
        state.library_count = 3;
        state.orientation = DisplayOrientation::LandscapeButtonsTop;

        let next = press(state, Button::PagePrevious);
        assert_eq!(next.selection, 1);

        let previous = press(next, Button::PageNext);
        assert_eq!(previous.selection, 0);
    }

    #[test]
    fn settings_typeface_cycles_custom_only_when_available() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state = state.apply_library_event(CTX, LibraryEvent::CustomFont { count: 1 });
        assert_eq!(state.selection, 0);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Merriweather);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Custom);
        assert_eq!(state.custom_font_index, 0);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Literata);
    }

    #[test]
    fn settings_typeface_cycles_through_multiple_custom_fonts() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state = state.apply_library_event(CTX, LibraryEvent::CustomFont { count: 3 });
        let state = press(state, Button::Confirm);
        assert_eq!(
            (state.font_family, state.custom_font_index),
            (FontFamily::Merriweather, 0)
        );
        let state = press(state, Button::Confirm);
        assert_eq!(
            (state.font_family, state.custom_font_index),
            (FontFamily::Custom, 0)
        );
        let state = press(state, Button::Confirm);
        assert_eq!(
            (state.font_family, state.custom_font_index),
            (FontFamily::Custom, 1)
        );
        let state = press(state, Button::Confirm);
        assert_eq!(
            (state.font_family, state.custom_font_index),
            (FontFamily::Custom, 2)
        );
        let state = press(state, Button::Confirm);
        assert_eq!(
            (state.font_family, state.custom_font_index),
            (FontFamily::Literata, 0)
        );
    }

    #[test]
    fn removing_custom_font_falls_back_to_literata() {
        let mut state = ReaderState::boot();
        state.custom_font_count = 2;
        state.font_family = FontFamily::Custom;
        state.custom_font_index = 1;
        // Shrinking the list below the selected index resets to 0.
        let state = state.apply_library_event(CTX, LibraryEvent::CustomFont { count: 1 });
        assert_eq!(state.font_family, FontFamily::Custom);
        assert_eq!(state.custom_font_index, 0);
        assert_eq!(state.custom_font_count, 1);

        let state = state.apply_library_event(CTX, LibraryEvent::CustomFont { count: 0 });
        assert_eq!(state.font_family, FontFamily::Literata);
        assert_eq!(state.custom_font_index, 0);
        assert_eq!(state.custom_font_count, 0);
    }

    #[test]
    fn library_restore_updates_progress_and_preferences() {
        let state = ReaderState::boot()
            .apply_library_event(CTX, LibraryEvent::CustomFont { count: 3 })
            .apply_library_event(
                CTX,
                LibraryEvent::Restored {
                    book_id: 2,
                    chapter: 4,
                    page: 12,
                    page_count: 0,
                    reading_orientation: DisplayOrientation::PortraitButtonsRight as u8,
                    refresh_policy: RefreshPolicy::FastOnly as u8,
                    font_size: FontSize::Large as u8,
                    line_spacing: LineSpacing::Compact as u8,
                    font_weight: FontWeight::Normal as u8,
                    font_family: FontFamily::Custom as u8,
                    custom_font_index: 2,
                    front_buttons: FrontButtons::PagesRight as u8,
                    alignment: Alignment::Left as u8,
                    margins: Margins::Wide as u8,
                },
            );
        assert_eq!(state.book_id, 2);
        assert_eq!(state.chapter, 4);
        assert_eq!(state.page, 12);
        assert_eq!(state.orientation, DisplayOrientation::PortraitButtonsRight);
        assert_eq!(state.refresh_policy, RefreshPolicy::FastOnly);
        assert_eq!(state.font_size, FontSize::Large);
        assert_eq!(state.line_spacing, LineSpacing::Compact);
        assert_eq!(state.font_family, FontFamily::Custom);
        assert_eq!(state.custom_font_index, 2);
        assert_eq!(state.alignment, Alignment::Left);
        assert_eq!(state.margins, Margins::Wide);
        assert_eq!(state.persisted().margins, Margins::Wide as u8);
        assert_eq!(state.persisted().custom_font_index, 2);
    }

    #[test]
    fn refresh_plan_cleans_after_type_settings_change() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        state.font_size = FontSize::Large;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
        planner.record_render(
            state.render_request(RenderKind::Page),
            RefreshMode::FastClean,
        );

        state.margins = Margins::Book;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn firmware_picker_uses_list_navigation_and_two_step_confirmation() {
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        state.selection = FIRMWARE_UPDATE_ROW;
        state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::FirmwareUpdate);
        assert_eq!(state.firmware_status, FirmwareUpdateStatus::Scanning);

        state = state.apply_library_event(CTX, LibraryEvent::FirmwareFiles { count: 3 });
        assert_eq!(state.firmware_status, FirmwareUpdateStatus::Ready);
        state = press(state, Button::Next);
        assert_eq!(state.selection, 1);
        state = press(state, Button::Confirm);
        assert_eq!(state.firmware_status, FirmwareUpdateStatus::Confirming);
        state = press(state, Button::Back);
        assert_eq!(state.firmware_status, FirmwareUpdateStatus::Ready);
        state = press(state, Button::Confirm);
        state = press(state, Button::Confirm);
        assert_eq!(state.firmware_status, FirmwareUpdateStatus::Staging);
    }

    #[test]
    fn refresh_plan_cleans_after_orientation_change() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        state.orientation = DisplayOrientation::LandscapeButtonsTop;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn refresh_plan_uses_fast_clean_for_view_changes_and_fast_for_selection() {
        let mut planner = RefreshPlanner::new();
        let mut request = ReaderState::boot().render_request(RenderKind::Boot);

        // Cold boot is the only render where panel contents are unknown,
        // so it keeps the deep multi-flash full waveform.
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
        planner.record_render(request, RefreshMode::Full);

        // The panel was just cleaned: painting the same view again has
        // nothing to clean.
        request.kind = RenderKind::Page;
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);

        // A change of view takes the one-flicker clean, however recently
        // the panel was cleaned.
        request.view = AppView::Settings;
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);

        // Cursor moves inside Settings ride the fast differential refresh,
        // and under FastOnly they never clean by themselves.
        for selection in 1..=DEFAULT_FULL_REFRESH_INTERVAL + 1 {
            request.selection = u16::from(selection);
            assert_eq!(planner.mode_for(request), RefreshMode::Fast);
            planner.record_render(request, RefreshMode::Fast);
        }

        request.view = AppView::Home;
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        request.view = AppView::Library;
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
    }

    #[test]
    fn refresh_plan_keeps_library_selection_fast() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Library;
        state.library_count = 3;
        let mut request = state.render_request(RenderKind::Page);

        planner.record_render(request, RefreshMode::Full);
        request.selection = 1;

        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn refresh_plan_cleans_the_page_after_a_loading_plate() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        planner.record_loading_plate(request, RefreshMode::Fast);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn refresh_plan_keeps_chapter_selection_fast() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Chapters;
        let mut request = state.render_request(RenderKind::Page);

        planner.record_render(request, RefreshMode::Full);
        request.selection = 1;

        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn refresh_plan_counts_fast_refreshes_and_resets_on_sleep() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.refresh_policy = RefreshPolicy::FullEveryTen;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        for _ in 0..DEFAULT_FULL_REFRESH_INTERVAL {
            assert_eq!(planner.mode_for(request), RefreshMode::Fast);
            planner.record_render(request, RefreshMode::Fast);
        }
        // Periodic mid-reading cleanup uses the one-flicker clean instead
        // of the jarring multi-flash full waveform.
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);

        // After a display sleep the panel shows the sleep screen the
        // firmware drew, so wake needs at most the one-flicker clean, and
        // the count starts again.
        planner.record_sleep();
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn waking_cleans_the_sleep_screen_off_the_panel() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        let request = state.render_request(RenderKind::Page);

        // Nothing says the panel shows the sleep screen.
        assert_eq!(planner.mode_for(request), RefreshMode::Full);

        planner.record_sleep();
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);

        // The reader's choice of a full refresh on every wake stands.
        state.refresh_policy = RefreshPolicy::FullOnWake;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::Full
        );

        // A sleep that failed part way leaves an unknown panel.
        planner.record_panel_unknown();
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
    }

    #[test]
    fn panel_refresh_failure_is_never_acknowledged_as_settled() {
        assert_eq!(
            display_refresh_outcome(true),
            (DisplayEvent::Settled, PowerEvent::DisplaySettled)
        );
        assert_eq!(
            display_refresh_outcome(false),
            (DisplayEvent::Failed, PowerEvent::DisplayFailed)
        );
    }

    #[test]
    fn unknown_panel_state_forces_reinit_and_full_refresh() {
        let mut planner = RefreshPlanner::new();
        let request = ReaderState::boot().render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);
        assert!(planner.screen_on());

        // A sleep that failed part way leaves the controller in an unknown
        // state: no fast diff against a frame the panel may not show, and
        // the render path re-inits because nothing is on screen.
        planner.record_panel_unknown();
        assert!(!planner.screen_on());
        assert!(planner.last_request().is_none());
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
    }

    #[test]
    fn refresh_plan_keeps_deep_full_for_cold_boot_only() {
        let mut planner = RefreshPlanner::new();
        let request = ReaderState::boot().render_request(RenderKind::Boot);

        // Cold boot: unknown panel contents, deep full waveform.
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
        planner.record_render(request, RefreshMode::Full);

        // Wake after sleep: known sleep-screen contents, one-flicker clean.
        planner.record_sleep();
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        planner.record_sleep();

        // Disabling fast refresh falls back to the deep full everywhere.
        let conservative = RefreshPlanner::new().with_fast_refresh_enabled(false);
        assert_eq!(conservative.mode_for(request), RefreshMode::Full);
    }

    #[test]
    fn full_on_wake_keeps_the_deep_full_after_sleep() {
        let mut state = ReaderState::boot();
        assert_eq!(state.refresh_policy, RefreshPolicy::FastOnly);
        state.refresh_policy = RefreshPolicy::FullOnWake;
        let request = state.render_request(RenderKind::Boot);

        // Seeded as the display task does after a deep-sleep wake.
        let mut planner = RefreshPlanner::new();
        planner.record_sleep();
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
        planner.record_render(request, RefreshMode::Full);

        // Only the wake differs: page turns stay fast.
        let turn = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for(turn), RefreshMode::Fast);
    }

    /// One of every StorageCommand variant, so the admission table below is
    /// exhaustive by construction: a new variant fails the count assertion
    /// until it is classified here.
    fn every_storage_command() -> [StorageCommand; 12] {
        let persisted = PersistedAppState {
            book_id: 0,
            chapter: 0,
            screen: 0,
            shell_orientation: 0,
            reading_orientation: 0,
            refresh_policy: 0,
            font_size: 0,
            line_spacing: 0,
            font_weight: 0,
            font_family: 0,
            custom_font_index: 0,
            front_buttons: 0,
            alignment: 0,
            margins: 0,
            source_hash: 0,
            source_size: 0,
        };
        let credentials = WifiCredentials::from_strs("ssid", "pass").unwrap();
        [
            StorageCommand::LoadCatalogCache,
            StorageCommand::RefreshCatalog,
            StorageCommand::OpenBook {
                request_id: 1,
                book_id: 1,
                index: 0,
                chapter: 0,
                target_pages: 0,
                type_settings: TypeSettings::DEFAULT,
                custom_font_index: 0,
                portrait: false,
            },
            StorageCommand::ExtendSection {
                request_id: 1,
                book_id: 1,
                index: 0,
                chapter: 0,
                target_pages: 0,
                type_settings: TypeSettings::DEFAULT,
                custom_font_index: 0,
                portrait: false,
            },
            StorageCommand::LoadChapters {
                request_id: 1,
                book_id: 1,
                index: 0,
            },
            StorageCommand::JumpChapter {
                request_id: 1,
                book_id: 1,
                index: 0,
                chapter: 0,
                type_settings: TypeSettings::DEFAULT,
                custom_font_index: 0,
                portrait: false,
            },
            StorageCommand::StoreProgress(persisted),
            StorageCommand::LoanSyncMemory,
            StorageCommand::StoreWifiCredentials(credentials),
            StorageCommand::ForgetWifiCredentials,
            StorageCommand::ScanFirmwareFiles,
            StorageCommand::StageFirmwareUpdate { index: 0 },
        ]
    }

    #[test]
    fn idle_sync_session_admits_everything_but_upload() {
        let session = SyncSession::Idle;
        assert!(!session.active());
        for command in every_storage_command() {
            assert!(session.admits(&command), "refused idle: {command:?}");
        }
        // Uploads only exist while the browser shelf is being served.
        assert!(!session.admits(&StorageCommand::ReceiveUpload));
    }

    #[test]
    fn loaned_sync_session_admits_only_loan_safe_commands() {
        let mut session = SyncSession::default();
        session.loan_granted();
        assert!(session.active());
        let mut admitted = 0;
        for command in every_storage_command() {
            let loan_safe = matches!(
                command,
                StorageCommand::StoreProgress(_) | StorageCommand::StoreWifiCredentials(_)
            );
            assert_eq!(
                session.admits(&command),
                loan_safe,
                "wrong admission while loaned: {command:?}"
            );
            admitted += usize::from(loan_safe);
        }
        assert_eq!(admitted, 2);
        assert!(session.admits(&StorageCommand::ReceiveUpload));
        // Notably refused: a second loan of memory that is already gone.
        assert!(!session.admits(&StorageCommand::LoanSyncMemory));
    }

    #[test]
    fn a_request_retries_at_the_page_it_resolved_to() {
        let settings = TypeSettings::DEFAULT;
        let retry = StorageCommand::ExtendSection {
            request_id: 7,
            book_id: 3,
            index: 2,
            chapter: 4,
            target_pages: 97,
            type_settings: settings,
            custom_font_index: 2,
            portrait: true,
        };
        for request in [
            StorageCommand::OpenBook {
                request_id: 7,
                book_id: 3,
                index: 2,
                chapter: 4,
                target_pages: 0,
                type_settings: settings,
                custom_font_index: 2,
                portrait: true,
            },
            StorageCommand::ExtendSection {
                request_id: 7,
                book_id: 3,
                index: 2,
                chapter: 4,
                target_pages: 120,
                type_settings: settings,
                custom_font_index: 2,
                portrait: true,
            },
            StorageCommand::JumpChapter {
                request_id: 7,
                book_id: 3,
                index: 2,
                chapter: 4,
                type_settings: settings,
                custom_font_index: 2,
                portrait: true,
            },
        ] {
            assert_eq!(request.retry_at_page(97), Some(retry), "{request:?}");
        }
        let StorageCommand::ExtendSection { target_pages, .. } =
            retry.retry_at_page(70_000).unwrap()
        else {
            panic!("a reader request");
        };
        assert_eq!(target_pages, u16::MAX);
        assert_eq!(StorageCommand::RefreshCatalog.retry_at_page(1), None);
    }

    /// Page 4 of a ten-page card book whose chapters start on pages 0, 3
    /// and 5, so the next page opens a chapter.
    fn reading_card_book() -> ReaderState {
        let mut state = card_book_state();
        state.view = AppView::Reading;
        state.page = 4;
        state.sd_page_count = 10;
        state.sd_complete = true;
        state.sd_chapter_count = 3;
        state.sd_chapter_pages[1] = 3;
        state.sd_chapter_pages[2] = 5;
        state.chapter = 1;
        state.selection = 1;
        state.battery_mv = 3_950;
        state.battery_percent = 64;
        state
    }

    #[test]
    fn next_page_prediction_matches_the_render_a_next_press_leads_to() {
        let raw_buttons = [
            Button::Back,
            Button::Confirm,
            Button::Previous,
            Button::Next,
            Button::PagePrevious,
            Button::PageNext,
        ];
        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
        ] {
            for front_buttons in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
                for complete in [true, false] {
                    let mut state = reading_card_book();
                    state.orientation = orientation;
                    state.front_buttons = front_buttons;
                    state.sd_complete = complete;
                    state.font_size = FontSize::Large;
                    state.alignment = Alignment::Left;
                    let predicted = state.next_page_request(CTX).expect("page 5 follows");
                    assert_eq!(predicted.page, 5);
                    let mut forward_keys = 0;
                    for button in raw_buttons {
                        let pressed = state.apply_input(
                            CTX,
                            InputEvent::Sample {
                                button: Some(button),
                                aux_raw: 1_234,
                                nav_raw: 56,
                                page_raw: 78,
                                battery_mv: 3_870,
                                battery_percent: 41,
                            },
                        );
                        if pressed.view != AppView::Reading || pressed.page != 5 {
                            continue;
                        }
                        forward_keys += 1;
                        // The firmware asks storage for the page and renders
                        // the state its answer leaves.
                        let answered = pressed.apply_library_event(
                            CTX,
                            LibraryEvent::PrefixLoaded {
                                request_id: 1,
                                book_id: state.book_id,
                                pages: 10,
                                chapters: 3,
                                current_chapter: 2,
                                chapter_pages: state.sd_chapter_pages,
                                complete,
                                page: Some(5),
                            },
                        );
                        let rendered = answered.render_request(RenderKind::Page);
                        assert!(rendered.reading_page_key().is_some());
                        assert_eq!(
                            rendered.reading_page_key(),
                            predicted.reading_page_key(),
                            "{orientation:?} {front_buttons:?} {button:?}"
                        );
                        // The press's own sample rides in the request, which
                        // is why staging compares keys and not requests.
                        assert_ne!(rendered, predicted);
                    }
                    assert_eq!(forward_keys, 2, "{orientation:?} {front_buttons:?}");
                }
            }
        }
    }

    #[test]
    fn no_next_page_is_predicted_past_the_end_or_outside_reading() {
        let mut last = reading_card_book();
        last.page = 9;
        assert_eq!(last.next_page_request(CTX), None);
        assert_eq!(press(last, Button::Next).page, 9);

        let mut prefix_end = last;
        prefix_end.sd_complete = false;
        assert_eq!(prefix_end.next_page_request(CTX), None);
        assert_eq!(press(prefix_end, Button::Next).pending_page, Some(10));

        let mut waiting = reading_card_book();
        waiting.pending_page = Some(5);
        assert_eq!(waiting.next_page_request(CTX), None);

        for view in [
            AppView::Home,
            AppView::Library,
            AppView::Chapters,
            AppView::Wireless,
            AppView::Settings,
            AppView::FirmwareUpdate,
        ] {
            let mut elsewhere = reading_card_book();
            elsewhere.view = view;
            assert_eq!(elsewhere.next_page_request(CTX), None, "{view:?}");
            let request = elsewhere.render_request(RenderKind::Page);
            assert_eq!(request.reading_page_key(), None);
        }

        let mut built_in = reading_card_book();
        built_in.book_id = 1;
        assert_eq!(built_in.next_page_request(CTX), None);
        assert_eq!(
            built_in.render_request(RenderKind::Page).reading_page_key(),
            None
        );
    }

    #[test]
    fn reading_page_key_tracks_what_the_page_draws_from() {
        let request = reading_card_book().render_request(RenderKind::Page);
        let key = request.reading_page_key().unwrap();
        let mut pressed = request;
        pressed.kind = RenderKind::Battery;
        pressed.chapter = 2;
        pressed.selection = 2;
        pressed.page_count = 0;
        pressed.last_button = Some(Button::PageNext);
        pressed.aux_raw = 1;
        pressed.nav_raw = 2;
        pressed.page_raw = 3;
        pressed.battery_mv = 3_700;
        pressed.battery_percent = 12;
        pressed.refresh_policy = RefreshPolicy::FullEveryTen;
        pressed.front_buttons = FrontButtons::PagesLeft;
        assert_eq!(pressed.reading_page_key(), Some(key));
        let mut other_page = request;
        other_page.page = 5;
        let mut flipped = request;
        flipped.orientation = DisplayOrientation::LandscapeButtonsTop;
        let mut heavier = request;
        heavier.font_weight = FontWeight::Heavy;
        let mut other_book = request;
        other_book.book_id += 1;
        for changed in [other_page, flipped, heavier, other_book] {
            assert_ne!(changed.reading_page_key(), Some(key));
        }
    }

    #[test]
    fn lipo_ocv_curve_is_clamped_monotonic_and_interpolated() {
        assert_eq!(lipo_battery_percent(0), 0);
        assert_eq!(lipo_battery_percent(3300), 0);
        assert_eq!(lipo_battery_percent(3680), 20);
        assert_eq!(lipo_battery_percent(3800), 50);
        assert_eq!(lipo_battery_percent(4060), 90);
        assert_eq!(lipo_battery_percent(4200), 100);
        assert_eq!(lipo_battery_percent(4350), 100);
        // Midpoint between (3720, 30) and (3760, 40) -> 35%.
        assert_eq!(lipo_battery_percent(3740), 35);
        // Non-decreasing across the full millivolt sweep.
        let mut prev = 0;
        for mv in 3200..=4300 {
            let pct = lipo_battery_percent(mv);
            assert!(pct >= prev, "non-monotonic at {mv} mV: {pct} < {prev}");
            assert!(pct <= 100);
            prev = pct;
        }
    }

    #[test]
    fn book_promoted_remaps_active_book_selection_and_commands() {
        assert_eq!(remap_promoted_index(3, 3, None), 0);
        assert_eq!(remap_promoted_index(0, 3, None), 1);
        assert_eq!(remap_promoted_index(2, 3, None), 3);
        assert_eq!(remap_promoted_index(4, 3, None), 4);
        // Full-band eviction bijection: from=6, evicted slot 3 -> target=9.
        let mut seen = [false; 10];
        for i in 0..10u16 {
            let mapped = remap_promoted_index(i, 6, Some(9));
            assert!(!seen[mapped as usize], "duplicate mapped index {mapped}");
            seen[mapped as usize] = true;
        }
        assert_eq!(remap_promoted_index(6, 6, Some(9)), 0);
        assert_eq!(remap_promoted_index(3, 6, Some(9)), 9);
        assert_eq!(remap_promoted_index(7, 6, Some(9)), 6);
        // Full-band eviction bijection: from=6, evicted slot 3 -> target=4.
        let mut seen2 = [false; 10];
        for i in 0..10u16 {
            let mapped = remap_promoted_index(i, 6, Some(4));
            assert!(!seen2[mapped as usize], "duplicate mapped index {mapped}");
            seen2[mapped as usize] = true;
        }
        assert_eq!(remap_promoted_index(6, 6, Some(4)), 0);
        assert_eq!(remap_promoted_index(3, 6, Some(4)), 4);
        assert_eq!(remap_promoted_index(4, 6, Some(4)), 5);

        assert_eq!(remap_promoted_book_id(1, 3, None), 1); // built-in unchanged
        assert_eq!(
            remap_promoted_book_id(ReaderSource::sd(3).book_id(), 3, None),
            ReaderSource::sd(0).book_id()
        );
        assert_eq!(
            remap_promoted_book_id(ReaderSource::sd(1).book_id(), 3, None),
            ReaderSource::sd(2).book_id()
        );

        let mut state = ReaderState::boot()
            .apply_library_event(CTX, LibraryEvent::Scanned { count: 5 })
            .apply_input(CTX, InputEvent::button(Button::Back)) // Home -> Library
            .apply_input(CTX, InputEvent::button(Button::Next))
            .apply_input(CTX, InputEvent::button(Button::Next))
            .apply_input(CTX, InputEvent::button(Button::Next)); // selection = 3
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.selection, 3);

        // Open index 3, then firmware promotes 3 -> 0.
        state = state.apply_input(CTX, InputEvent::button(Button::Confirm));
        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.book_id, ReaderSource::sd(3).book_id());
        state = state.apply_library_event(
            CTX,
            LibraryEvent::BookPromoted {
                from: 3,
                evicted_to: None,
            },
        );
        assert_eq!(state.book_id, ReaderSource::sd(0).book_id());

        // StorageCommand remapping keeps queued open/progress commands aligned.
        let cmd = StorageCommand::OpenBook {
            request_id: 7,
            book_id: ReaderSource::sd(3).book_id(),
            index: 3,
            chapter: 0,
            target_pages: 0,
            type_settings: TypeSettings::DEFAULT,
            custom_font_index: 0,
            portrait: false,
        };
        match cmd.remap_promoted_book(3, None) {
            StorageCommand::OpenBook { book_id, index, .. } => {
                assert_eq!(book_id, ReaderSource::sd(0).book_id());
                assert_eq!(index, 0);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
