//! Browser build of the X4/X3 emulator and Zero-Install Custom Font Studio:
//! the firmware's reducer, renderer, reading surface, EPUB/image pipeline,
//! and X4FT font pack builder compiled to wasm32-unknown-unknown behind a
//! small raw C ABI. No wasm-bindgen — just scalars and linear-memory pointers.

mod books;
mod epub_loader;
mod font_studio;

use app_core::{
    AppView, Button, DisplayOrientation, InputEvent, LibraryEvent, ReaderSource, RefreshPlanner,
    RenderKind, StorageCommand, SyncEvent, SyncStatus, WifiSsid, MAX_SD_CHAPTERS,
};
use books::{BookStore, SHELF};
use display::epd::RefreshMode;
use display::fb::Framebuffer;
use display::font::TypeSettings;
use display::{HEIGHT, WIDTH};
use epub_loader::LoadedEpub;
use font_studio::FontStudio;
use ui::app_render::{
    render_request as render_shared, render_sleep as render_shared_sleep, UiRenderModel,
};
use ui::reading::ReadingBlocks;
use ui::{UiBook, UiLibraryStatus, UiTocItem};

const PAPER: [u8; 3] = [238, 236, 226];
const INK: [u8; 3] = [22, 22, 20];

/// Simulated card latencies, in ms of the caller's clock.
const OPEN_BOOK_MS: f64 = 650.0;
const REOPEN_BOOK_MS: f64 = 180.0;

/// Cap on user-dropped EPUBs kept on the virtual shelf in one browser session.
const MAX_DROPPED_EPUBS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadStatus {
    Empty,
    Loading,
    Ready,
}

enum Op {
    FinishOpen { book_index: u16 },
    Sync(SyncEvent),
}

struct WebEmulator {
    state: app_core::ReaderState,
    ctx: app_core::ReducerContext,
    planner: RefreshPlanner,
    fb: Framebuffer,
    rgba: Vec<u8>,
    sleeping: bool,
    /// Dropped editions standing in for a built-in book, by shelf index.
    editions: [Option<LoadedEpub>; SHELF.len()],
    epubs: Vec<LoadedEpub>,
    last_epub_title: String,
    last_epub_author: String,
    last_epub_error: String,
    store: Option<BookStore>,
    store_book: Option<u16>,
    load_status: LoadStatus,
    ops: Vec<(f64, Op)>,
    frame_seq: u32,
    last_refresh: u32,
    snapshot: [u32; 12],
}

impl WebEmulator {
    fn boot() -> Self {
        let mut emu = Self {
            state: app_core::ReaderState::boot(),
            ctx: app_core::ReducerContext::new(1, 4),
            planner: RefreshPlanner::new(),
            fb: Framebuffer::new(),
            rgba: vec![0; WIDTH * HEIGHT * 4],
            sleeping: false,
            editions: [const { None }; SHELF.len()],
            epubs: Vec::new(),
            last_epub_title: String::new(),
            last_epub_author: String::new(),
            last_epub_error: String::new(),
            store: None,
            store_book: None,
            load_status: LoadStatus::Empty,
            ops: Vec::new(),
            frame_seq: 0,
            last_refresh: 0,
            snapshot: [0; 12],
        };
        emu.state = emu.state.apply_library_event(
            emu.ctx,
            LibraryEvent::Scanned {
                count: SHELF.len() as u16,
            },
        );
        emu.restore_active_book(ReaderSource::sd(0).book_id(), 0, 0);
        // The firmware's boot probe of /XTEINK/WIFI.BIN, pretended: a saved
        // network so the Wireless screen opens on the connect/forget offer.
        // Forgetting it exposes the portal flow, which "saves" it back.
        emu.state = emu
            .state
            .apply_sync_event(SyncEvent::NetworkSaved(home_network()));
        emu.hydrate_book_metadata(0);
        emu.apply_loaded_metadata(0);
        emu.render(RenderKind::Boot);
        emu
    }

    fn shelf_len(&self) -> usize {
        SHELF.len() + self.epubs.len()
    }

    /// Put a parsed EPUB on the shelf and return its index. An edition of a
    /// built-in book takes that book's place; one dropped before is replaced;
    /// anything else is appended up to the cap.
    fn shelve(&mut self, loaded: LoadedEpub) -> u16 {
        if let Some(built_in) = SHELF
            .iter()
            .position(|book| is_edition_of(book, &loaded.title, &loaded.author))
        {
            self.editions[built_in] = Some(loaded);
            return built_in as u16;
        }
        let custom_idx = if let Some(existing) = self
            .epubs
            .iter()
            .position(|e| e.title == loaded.title && e.author == loaded.author)
        {
            self.epubs[existing] = loaded;
            existing
        } else if self.epubs.len() >= MAX_DROPPED_EPUBS {
            let last = self.epubs.len() - 1;
            self.epubs[last] = loaded;
            last
        } else {
            self.epubs.push(loaded);
            self.epubs.len() - 1
        };
        (SHELF.len() + custom_idx) as u16
    }

    /// Parse a dropped `.epub` byte slice and mount it onto the virtual shelf
    /// without changing the active view, book, chapter, or page.
    fn mount_epub(&mut self, bytes: Vec<u8>) -> Result<u16, String> {
        self.last_epub_error.clear();
        let loaded = LoadedEpub::from_bytes(bytes)?;
        self.last_epub_title = loaded.title.clone();
        self.last_epub_author = loaded.author.clone();

        let book_index = self.shelve(loaded);
        if self.store_book == Some(book_index) {
            self.store = None;
            self.store_book = None;
            self.load_status = LoadStatus::Empty;
        }
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::Scanned {
                count: self.shelf_len() as u16,
            },
        );
        Ok(book_index)
    }

    /// Parse a dropped `.epub` byte slice, mount it onto the virtual shelf,
    /// and open it directly in the reader view.
    fn load_epub(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.last_epub_error.clear();
        let mut loaded = LoadedEpub::from_bytes(bytes)?;
        let store = loaded.build_store(
            self.state.type_settings(),
            app_core::is_portrait(self.state.orientation),
        )?;

        self.last_epub_title = loaded.title.clone();
        self.last_epub_author = loaded.author.clone();

        let book_index = self.shelve(loaded);

        // Cancel any pending async open ops from an earlier button press.
        self.ops
            .retain(|(_, op)| !matches!(op, Op::FinishOpen { .. }));
        self.sleeping = false;
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::Scanned {
                count: self.shelf_len() as u16,
            },
        );
        self.restore_active_book(ReaderSource::sd(book_index).book_id(), 0, 0);
        self.store = Some(store);
        self.store_book = Some(book_index);
        self.load_status = LoadStatus::Ready;
        self.apply_loaded_metadata(book_index);
        self.state.view = AppView::Reading;
        self.render(RenderKind::Page);
        Ok(())
    }

    fn set_view_state(&mut self, view: u32, selection: u32, sleeping: bool) {
        self.state.view = match view {
            0 => AppView::Home,
            1 => AppView::Library,
            2 => AppView::Reading,
            3 => AppView::Chapters,
            4 => AppView::Wireless,
            5 => AppView::Settings,
            6 => AppView::FirmwareUpdate,
            _ => AppView::Home,
        };
        let max_sel = match self.state.view {
            AppView::Library => self.shelf_len().saturating_sub(1),
            AppView::Chapters => self
                .store
                .as_ref()
                .map(|s| s.chapters.len().saturating_sub(1))
                .unwrap_or(0),
            _ => u16::MAX as usize,
        };
        self.state.selection = (selection as usize).min(max_sel) as u16;
        self.sleeping = sleeping;
        if sleeping {
            self.render_sleep();
        } else {
            self.render(RenderKind::Page);
        }
    }

    fn input(&mut self, button: Button, now: f64) {
        if button == Button::Power {
            if self.sleeping {
                self.sleeping = false;
                self.state.view = AppView::Home;
                self.render(RenderKind::Page);
            } else {
                self.sleeping = true;
                self.render_sleep();
            }
            return;
        }
        if self.sleeping {
            return;
        }
        let previous = self.state;
        self.state = self.state.apply_input(
            self.ctx,
            InputEvent::Sample {
                button: Some(button),
                aux_raw: 2000,
                nav_raw: 0,
                page_raw: 0,
                battery_mv: 4012,
                battery_percent: 87,
            },
        );

        if let Some(command) = storage_command_for_transition(previous, self.state) {
            match command {
                StorageCommand::OpenBook { book_id, .. } => {
                    let book_index = ReaderSource::from_book_id(book_id).sd_index().unwrap_or(0);
                    let warm = self.store_ready_for(book_index);
                    if !warm {
                        self.load_status = LoadStatus::Loading;
                    }
                    let delay = if warm { REOPEN_BOOK_MS } else { OPEN_BOOK_MS };
                    self.ops.push((now + delay, Op::FinishOpen { book_index }));
                }
                _ => {}
            }
        }

        if self.state.sync_status == SyncStatus::StartingHotspot
            && previous.sync_status != SyncStatus::StartingHotspot
        {
            self.ops.push((now + 900.0, Op::Sync(SyncEvent::HotspotUp)));
        }
        if self.state.sync_status == SyncStatus::Starting
            && previous.sync_status != SyncStatus::Starting
        {
            if self.state.wifi_network_saved() {
                // The real session joins the network and then serves the book
                // upload page until the user finishes; there is no separate
                // progress-exchange step to pretend at.
                self.ops
                    .push((now + 500.0, Op::Sync(SyncEvent::Connecting)));
                self.ops.push((
                    now + 1600.0,
                    Op::Sync(SyncEvent::Connected([192, 168, 1, 27])),
                ));
                self.ops.push((
                    now + 2600.0,
                    Op::Sync(SyncEvent::Serving([192, 168, 1, 27])),
                ));
            } else {
                // No saved network: the onboarding hotspot comes up and a
                // pretend phone submits credentials a few seconds later.
                self.ops.push((now + 900.0, Op::Sync(SyncEvent::PortalUp)));
                self.ops.push((
                    now + 7000.0,
                    Op::Sync(SyncEvent::CredentialsSaved(home_network())),
                ));
            }
        }
        if self.state.view != AppView::Wireless {
            self.ops.retain(|(_, op)| !matches!(op, Op::Sync(_)));
        }

        self.render(RenderKind::Page);
    }

    fn tick(&mut self, now: f64) {
        let mut due: Vec<Op> = Vec::new();
        self.ops.retain_mut(|(deadline, op)| {
            if *deadline <= now {
                due.push(match op {
                    Op::FinishOpen { book_index } => Op::FinishOpen {
                        book_index: *book_index,
                    },
                    Op::Sync(event) => Op::Sync(*event),
                });
                false
            } else {
                true
            }
        });
        for op in due {
            match op {
                Op::FinishOpen { book_index } => self.finish_open(book_index),
                Op::Sync(event) => {
                    if self.state.view == AppView::Wireless {
                        self.state = self.state.apply_sync_event(event);
                        self.render(RenderKind::Page);
                    }
                }
            }
        }
    }

    fn store_ready_for(&self, book_index: u16) -> bool {
        let layout_current = self.store.as_ref().is_some_and(|store| {
            store.type_settings() == self.state.type_settings()
                && ReadingBlocks::page_box(store)
                    == ui::reading::PageBox::for_layout(
                        app_core::is_portrait(self.state.orientation),
                        self.state.margins,
                    )
        });
        self.store_book == Some(book_index)
            && layout_current
            && self.load_status == LoadStatus::Ready
    }

    fn finish_open(&mut self, book_index: u16) {
        self.hydrate_book_metadata(book_index);
        if let Some(store) = self.store.as_ref() {
            let last_page = store.page_count().saturating_sub(1);
            if self.state.page > last_page {
                self.state.page = last_page;
            }
        }
        self.apply_loaded_metadata(book_index);
        self.render(RenderKind::Page);
    }

    fn hydrate_book_metadata(&mut self, book_index: u16) {
        if self.store_ready_for(book_index) {
            return;
        }
        let settings = self.state.type_settings();
        let portrait = app_core::is_portrait(self.state.orientation);
        let idx = usize::from(book_index);
        if let Some(epub) = epub_at(&mut self.editions, &mut self.epubs, idx) {
            if let Ok(store) = epub.build_store(settings, portrait) {
                self.store = Some(store);
                self.store_book = Some(book_index);
                self.load_status = LoadStatus::Ready;
                return;
            }
        }
        let source = &SHELF[idx % SHELF.len()];
        self.store = Some(BookStore::build(source, settings, portrait));
        self.store_book = Some(book_index);
        self.load_status = LoadStatus::Ready;
    }

    fn apply_loaded_metadata(&mut self, book_index: u16) {
        let store = self.store.as_ref().unwrap();
        let mut chapter_pages = [0u16; MAX_SD_CHAPTERS];
        for (slot, chapter) in chapter_pages.iter_mut().zip(store.chapters.iter()) {
            *slot = chapter.start_page;
        }
        let event = LibraryEvent::Loaded {
            book_id: ReaderSource::sd(book_index).book_id(),
            pages: store.page_count(),
            chapters: store.chapters.len().max(1).min(u16::MAX as usize) as u16,
            current_chapter: store.chapter_for_page(self.state.page),
            chapter_pages,
        };
        self.state = self.state.apply_library_event(self.ctx, event);
    }

    fn restore_active_book(&mut self, book_id: u32, chapter: u32, page: u32) {
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::Restored {
                book_id,
                chapter: chapter.min(u16::MAX as u32) as u16,
                page,
                page_count: 0,
                reading_orientation: self.state.orientation as u8,
                refresh_policy: self.state.refresh_policy as u8,
                font_size: self.state.font_size as u8,
                line_spacing: self.state.line_spacing as u8,
                font_weight: self.state.font_weight as u8,
                font_family: self.state.font_family as u8,
                custom_font_index: self.state.custom_font_index,
                front_buttons: self.state.front_buttons as u8,
                alignment: self.state.alignment as u8,
                margins: self.state.margins as u8,
            },
        );
    }

    fn restore(&mut self, snapshot: [u32; 12]) {
        let saved_idx = ReaderSource::from_book_id(snapshot[0])
            .sd_index()
            .unwrap_or(0);
        let (book_id, chapter, page, book_index) = if usize::from(saved_idx) < self.shelf_len() {
            (snapshot[0], snapshot[1], snapshot[2], saved_idx)
        } else {
            (ReaderSource::sd(0).book_id(), 0, 0, 0)
        };
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::Restored {
                book_id,
                chapter: chapter.min(u16::MAX as u32) as u16,
                page,
                page_count: 0,
                reading_orientation: snapshot[3] as u8,
                refresh_policy: snapshot[4] as u8,
                font_size: snapshot[5] as u8,
                line_spacing: snapshot[6] as u8,
                font_weight: snapshot[7] as u8,
                font_family: snapshot[8] as u8,
                custom_font_index: 0,
                front_buttons: snapshot[9] as u8,
                alignment: snapshot[10] as u8,
                margins: snapshot[11] as u8,
            },
        );
        self.hydrate_book_metadata(book_index);
        if let Some(store) = self.store.as_ref() {
            let last_page = store.page_count().saturating_sub(1);
            if self.state.page > last_page {
                self.state.page = last_page;
            }
        }
        self.apply_loaded_metadata(book_index);
        self.render(RenderKind::Page);
    }

    fn refresh_snapshot(&mut self) {
        let persisted = self.state.persisted();
        self.snapshot = [
            persisted.book_id,
            u32::from(persisted.chapter),
            persisted.screen,
            u32::from(persisted.reading_orientation),
            u32::from(persisted.refresh_policy),
            u32::from(persisted.font_size),
            u32::from(persisted.line_spacing),
            u32::from(persisted.font_weight),
            u32::from(persisted.font_family),
            u32::from(persisted.front_buttons),
            u32::from(persisted.alignment),
            u32::from(persisted.margins),
        ];
    }

    fn render(&mut self, kind: RenderKind) {
        let request = self.state.render_request(kind);
        let sd_reading =
            request.view == AppView::Reading && ReaderSource::from_book_id(request.book_id).is_sd();
        if sd_reading {
            self.fb
                .set_frame(ui::app_render::fb_frame(request.orientation));
            self.fb.clear(true);
            self.draw_reader_page(request);
        } else {
            self.draw_shell(request, false);
        }
        self.finish_frame(request);
    }

    fn render_sleep(&mut self) {
        let request = self.state.render_request(RenderKind::Page);
        self.draw_shell(request, true);
        self.blit();
        self.planner.record_sleep();
        self.last_refresh = RefreshMode::Full as u32 + 1;
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }

    fn finish_frame(&mut self, request: app_core::RenderRequest) {
        let mode = self.planner.mode_for(request);
        self.planner.record_render(request, mode);
        self.last_refresh = mode as u32 + 1;
        self.blit();
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }

    /// Everything except the SD reading page goes through the shared shell
    /// renderer, exactly as the firmware's `views::render` does.
    fn draw_shell(&mut self, request: app_core::RenderRequest, sleep: bool) {
        let book_index = ReaderSource::from_book_id(request.book_id)
            .sd_index()
            .unwrap_or(0);
        let (title, author) = book_meta_of(&self.editions, &self.epubs, book_index);
        let mut entries: Vec<&str> = Vec::with_capacity(self.shelf_len());
        for (book, edition) in SHELF.iter().zip(&self.editions) {
            entries.push(edition.as_ref().map_or(book.title, |e| e.title.as_str()));
        }
        for epub in &self.epubs {
            entries.push(epub.title.as_str());
        }

        let mut toc: Vec<UiTocItem<'_>> = Vec::new();
        let mut chapter_title = "";
        if self.store_book == Some(book_index) && self.load_status == LoadStatus::Ready {
            if let Some(store) = self.store.as_ref() {
                for chapter in &store.chapters {
                    toc.push(UiTocItem {
                        title: chapter.title.as_str(),
                        level: 1,
                        page: u32::from(chapter.start_page) + 1,
                    });
                }
                if let Some(chapter) = store.chapters.get(request.chapter as usize) {
                    chapter_title = chapter.title.as_str();
                }
            }
        }

        let progress = if request.page_count > 1 {
            (((request.page + 1).min(request.page_count) as u64 * 1000) / request.page_count as u64)
                as u16
        } else {
            0
        };

        let model = UiRenderModel {
            active_book: UiBook {
                title,
                author,
                progress_permille: progress,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &entries,
            library_window_start: 0,
            library_recent_count: 0,
            firmware_entries: &[],
            chapters: &toc,
            chapters_window_start: 0,
            chapters_total: toc.len() as u16,
            chapter_title,
            custom_font_name: "",
        };
        if sleep {
            render_shared_sleep(&mut self.fb, request, &model);
        } else {
            render_shared(&mut self.fb, request, &model);
        }
    }

    /// The firmware's SD reading page: body blocks through `ui::reading`,
    /// real Atkinson-dithered images for dropped EPUBs, the page-in-chapter
    /// counter in the footer, or the loading book plate while busy.
    fn draw_reader_page(&mut self, request: app_core::RenderRequest) {
        let book_index = ReaderSource::from_book_id(request.book_id)
            .sd_index()
            .unwrap_or(0);
        if !self.store_ready_for(book_index) {
            let (title, author) = book_meta_of(&self.editions, &self.epubs, book_index);
            ui::reading::draw_reading_bookplate(&mut self.fb, title, author);
            return;
        }
        let store = self.store.as_ref().unwrap();
        let page = store.page(request.page);
        let idx = usize::from(book_index);
        if let Some(epub) = epub_at(&mut self.editions, &mut self.epubs, idx) {
            ui::reading::draw_reading_page_body(&mut self.fb, store, page, |fb, image| {
                epub.draw_image(fb, image)
            });
        } else {
            ui::reading::draw_reading_page_body(
                &mut self.fb,
                store,
                page,
                ui::reading::draw_image_placeholder,
            );
        }

        let (current, total) = store.chapter_page_position(request.page);
        let label = format!("{}/{}", current, total);
        ui::reading::draw_reading_page_counter_aligned(
            &mut self.fb,
            &label,
            request.orientation == DisplayOrientation::LandscapeButtonsTop,
        );
    }

    /// Convert the panel-mounted framebuffer (rows mirrored for the upside-down
    /// panel) to viewer-oriented RGBA.
    fn blit(&mut self) {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let color = if self.fb.native_pixel(x, HEIGHT - 1 - y) {
                    PAPER
                } else {
                    INK
                };
                let offset = (y * WIDTH + x) * 4;
                self.rgba[offset] = color[0];
                self.rgba[offset + 1] = color[1];
                self.rgba[offset + 2] = color[2];
                self.rgba[offset + 3] = 255;
            }
        }
    }
}

/// The EPUB at a shelf index: an edition of a built-in book, or a dropped one.
fn epub_at<'a>(
    editions: &'a mut [Option<LoadedEpub>],
    epubs: &'a mut [LoadedEpub],
    idx: usize,
) -> Option<&'a mut LoadedEpub> {
    if idx < editions.len() {
        editions[idx].as_mut()
    } else {
        epubs.get_mut(idx - SHELF.len())
    }
}

/// Whether an EPUB is the built-in `book`, perhaps with more after the title
/// ("..., Illustrated").
fn is_edition_of(book: &books::BookSource, title: &str, author: &str) -> bool {
    let title = title.replace('\u{2019}', "'");
    author == book.author
        && title
            .strip_prefix(book.title)
            .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

fn book_meta_of<'a>(
    editions: &'a [Option<LoadedEpub>],
    epubs: &'a [LoadedEpub],
    book_index: u16,
) -> (&'a str, &'a str) {
    let idx = usize::from(book_index);
    let epub = if idx < SHELF.len() {
        editions[idx].as_ref()
    } else {
        epubs.get(idx - SHELF.len())
    };
    match epub {
        Some(epub) => (epub.title.as_str(), epub.author.as_str()),
        None => {
            let src = SHELF.get(idx).unwrap_or(&SHELF[0]);
            (src.title, src.author)
        }
    }
}

fn home_network() -> WifiSsid {
    WifiSsid::new("HOME-WIFI").unwrap()
}

/// The desktop emulator's transition-to-storage-command mapping, verbatim.
fn storage_command_for_transition(
    previous: app_core::ReaderState,
    next: app_core::ReaderState,
) -> Option<StorageCommand> {
    let index = ReaderSource::from_book_id(next.book_id).sd_index()?;
    if next.view != AppView::Reading {
        return None;
    }

    if previous.book_id != next.book_id
        || previous.chapter != next.chapter
        || previous.view != AppView::Reading
    {
        return Some(StorageCommand::OpenBook {
            request_id: 0,
            book_id: next.book_id,
            index,
            chapter: next.chapter,
            target_pages: 5,
            type_settings: next.type_settings(),
            custom_font_index: next.custom_font_index,
            portrait: app_core::is_portrait(next.orientation),
        });
    }

    if next.page.saturating_add(2) >= next.sd_page_count {
        return Some(StorageCommand::ExtendSection {
            request_id: 0,
            book_id: next.book_id,
            index,
            chapter: next.chapter,
            target_pages: next.page.saturating_add(5).min(u16::MAX as u32) as u16,
            type_settings: next.type_settings(),
            custom_font_index: next.custom_font_index,
            portrait: app_core::is_portrait(next.orientation),
        });
    }

    if previous.page != next.page {
        return Some(StorageCommand::StoreProgress(next.persisted()));
    }

    None
}

// ---------------------------------------------------------------------------
// Raw wasm ABI. Single-threaded by construction; the browser calls in on one
// thread and every export goes through the same static cells.

static mut EMULATOR: Option<WebEmulator> = None;
static mut STUDIO: Option<FontStudio> = None;

fn emulator() -> &'static mut WebEmulator {
    unsafe {
        #[allow(static_mut_refs)]
        EMULATOR.get_or_insert_with(WebEmulator::boot)
    }
}

fn studio() -> &'static mut FontStudio {
    unsafe {
        #[allow(static_mut_refs)]
        STUDIO.get_or_insert_with(FontStudio::new)
    }
}

#[no_mangle]
pub extern "C" fn x4_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(len.max(1));
    let ptr = buf.as_mut_ptr();
    core::mem::forget(buf);
    ptr
}

/// # Safety
/// `ptr` must have been returned by `x4_alloc(len)` and not yet freed.
#[no_mangle]
pub unsafe extern "C" fn x4_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        drop(Vec::from_raw_parts(ptr, 0, len.max(1)));
    }
}

#[no_mangle]
pub extern "C" fn x4_width() -> u32 {
    WIDTH as u32
}

#[no_mangle]
pub extern "C" fn x4_height() -> u32 {
    HEIGHT as u32
}

#[no_mangle]
pub extern "C" fn x4_boot() {
    emulator();
}

#[no_mangle]
pub extern "C" fn x4_key(button: u32, now_ms: f64) {
    let button = match button {
        0 => Button::Power,
        1 => Button::Back,
        2 => Button::Confirm,
        3 => Button::Previous,
        4 => Button::Next,
        5 => Button::PagePrevious,
        _ => Button::PageNext,
    };
    emulator().input(button, now_ms);
}

#[no_mangle]
pub extern "C" fn x4_tick(now_ms: f64) {
    emulator().tick(now_ms);
}

#[no_mangle]
pub extern "C" fn x4_frame_ptr() -> *const u8 {
    emulator().rgba.as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_frame_seq() -> u32 {
    emulator().frame_seq
}

/// Refresh mode of the most recent panel write: 0 none, 1 full, 2 fast,
/// 3 fast-clean (RefreshMode discriminant + 1).
#[no_mangle]
pub extern "C" fn x4_last_refresh() -> u32 {
    emulator().last_refresh
}

#[no_mangle]
pub extern "C" fn x4_sleeping() -> u32 {
    emulator().sleeping as u32
}

#[no_mangle]
pub extern "C" fn x4_snapshot_ptr() -> *const u32 {
    let emu = emulator();
    emu.refresh_snapshot();
    emu.snapshot.as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_restore(
    book_id: u32,
    chapter: u32,
    page: u32,
    orientation: u32,
    policy: u32,
    size: u32,
    spacing: u32,
    weight: u32,
    family: u32,
    front_buttons: u32,
    alignment: u32,
    margins: u32,
) {
    emulator().restore([
        book_id,
        chapter,
        page,
        orientation,
        policy,
        size,
        spacing,
        weight,
        family,
        front_buttons,
        alignment,
        margins,
    ]);
}

#[no_mangle]
pub extern "C" fn x4_view() -> u32 {
    emulator().state.view as u32
}

#[no_mangle]
pub extern "C" fn x4_selection() -> u32 {
    u32::from(emulator().state.selection)
}

#[no_mangle]
pub extern "C" fn x4_set_view(view: u32, selection: u32, sleeping: u32) {
    emulator().set_view_state(view, selection, sleeping != 0);
}

/// Mount a dropped `.epub` file onto the virtual shelf without changing the
/// active view, book, chapter, or page (used when preserving dropped books
/// across X4 <-> X3 switches before `x4_restore`).
/// Returns `1` on success, `0` on error (see `x4_epub_error_ptr`/`len`).
///
/// # Safety
/// If `ptr` is non-null and `len > 0`, `ptr..ptr.add(len)` must be valid for reads.
#[no_mangle]
pub unsafe extern "C" fn x4_mount_epub(ptr: *const u8, len: usize) -> u32 {
    let emu = emulator();
    if ptr.is_null() || len == 0 {
        emu.last_epub_error = "Empty EPUB buffer".to_string();
        return 0;
    }
    let slice = core::slice::from_raw_parts(ptr, len);
    match emu.mount_epub(slice.to_vec()) {
        Ok(_) => 1,
        Err(err) => {
            emu.last_epub_error = err;
            0
        }
    }
}

/// Load a user-dropped `.epub` file from WASM linear memory, mount it onto
/// the virtual shelf, and open it directly in the emulator.
/// Returns `1` on success, `0` on error (see `x4_epub_error_ptr`/`len`).
///
/// # Safety
/// If `ptr` is non-null and `len > 0`, `ptr..ptr.add(len)` must be valid for reads.
#[no_mangle]
pub unsafe extern "C" fn x4_load_epub(ptr: *const u8, len: usize) -> u32 {
    let emu = emulator();
    if ptr.is_null() || len == 0 {
        emu.last_epub_error = "Empty EPUB buffer".to_string();
        return 0;
    }
    let slice = core::slice::from_raw_parts(ptr, len);
    match emu.load_epub(slice.to_vec()) {
        Ok(()) => 1,
        Err(err) => {
            emu.last_epub_error = err;
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn x4_epub_title_ptr() -> *const u8 {
    emulator().last_epub_title.as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_epub_title_len() -> usize {
    emulator().last_epub_title.len()
}

#[no_mangle]
pub extern "C" fn x4_epub_author_ptr() -> *const u8 {
    emulator().last_epub_author.as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_epub_author_len() -> usize {
    emulator().last_epub_author.len()
}

#[no_mangle]
pub extern "C" fn x4_epub_error_ptr() -> *const u8 {
    emulator().last_epub_error.as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_epub_error_len() -> usize {
    emulator().last_epub_error.len()
}

// ---------------------------------------------------------------------------
// Custom Font Studio WASM exports

/// Upload or clear a `.ttf`/`.otf` face for `style` (0 Regular, 1 Italic,
/// 2 Bold, 3 Bold Italic). Pass `len == 0` to clear a slot. Returns `1` on
/// success, `0` on validation error.
///
/// # Safety
/// If `ptr` is non-null and `len > 0`, `ptr..ptr.add(len)` must be valid for reads.
#[no_mangle]
pub unsafe extern "C" fn x4_font_set_face(style: u32, ptr: *const u8, len: usize) -> u32 {
    let bytes = if ptr.is_null() || len == 0 {
        &[][..]
    } else {
        core::slice::from_raw_parts(ptr, len)
    };
    u32::from(studio().set_face(style as u8, bytes))
}

#[no_mangle]
pub extern "C" fn x4_font_name_ptr() -> *const u8 {
    studio().detected_name().as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_font_name_len() -> usize {
    studio().detected_name().len()
}

/// Render a live 1-bit e-ink reading preview into the studio RGBA buffer.
/// `mode`: 0 = all 3 sizes specimen, 1 = 19px page, 2 = 22px page, 3 = 26px page.
///
/// # Safety
/// If `name_ptr` is non-null and `name_len > 0`, `name_ptr..name_ptr.add(name_len)`
/// must be valid for reads.
#[no_mangle]
pub unsafe extern "C" fn x4_font_preview(
    width: u32,
    height: u32,
    upright_threshold: u32,
    italic_threshold: u32,
    mode: u32,
    name_ptr: *const u8,
    name_len: usize,
) -> u32 {
    let name = if name_ptr.is_null() || name_len == 0 {
        ""
    } else {
        let bytes = core::slice::from_raw_parts(name_ptr, name_len);
        core::str::from_utf8(bytes).unwrap_or("")
    };
    u32::from(studio().render_preview(
        width as usize,
        height as usize,
        upright_threshold.min(255) as u8,
        italic_threshold.min(255) as u8,
        mode,
        name,
    ))
}

#[no_mangle]
pub extern "C" fn x4_font_preview_ptr() -> *const u8 {
    studio().preview_rgba().as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_font_preview_len() -> usize {
    studio().preview_rgba().len()
}

/// Build the full `X4FT` v1 `.FNT` binary pack from the currently loaded faces.
/// Returns `1` on success, `0` on error.
///
/// # Safety
/// If `name_ptr` is non-null and `name_len > 0`, `name_ptr..name_ptr.add(name_len)`
/// must be valid for reads.
#[no_mangle]
pub unsafe extern "C" fn x4_font_build(
    name_ptr: *const u8,
    name_len: usize,
    upright_threshold: u32,
    italic_threshold: u32,
) -> u32 {
    let name = if name_ptr.is_null() || name_len == 0 {
        ""
    } else {
        let bytes = core::slice::from_raw_parts(name_ptr, name_len);
        core::str::from_utf8(bytes).unwrap_or("")
    };
    u32::from(studio().build_pack(
        name,
        upright_threshold.min(255) as u8,
        italic_threshold.min(255) as u8,
    ))
}

#[no_mangle]
pub extern "C" fn x4_font_pack_ptr() -> *const u8 {
    studio().built_pack().as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_font_pack_len() -> usize {
    studio().built_pack().len()
}

#[no_mangle]
pub extern "C" fn x4_font_error_ptr() -> *const u8 {
    studio().last_error().as_ptr()
}

#[no_mangle]
pub extern "C" fn x4_font_error_len() -> usize {
    studio().last_error().len()
}

// TypeSettings is compared in store_ready_for; keep the import used even in
// builds where inference would otherwise drop it.
#[allow(dead_code)]
fn _settings_witness(settings: TypeSettings) -> TypeSettings {
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::font_pack::{
        decode_font_pack_name, FontPackFaceRecord, FontPackHeader, FontPackKerningRecord,
        FONT_PACK_CODEPOINT_COUNT, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES,
        FONT_PACK_KERNING_BYTES, FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE,
        FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
    };

    #[test]
    fn loading_bookplate_is_centered_in_every_drawing_frame() {
        let mut emu = WebEmulator::boot();
        emu.state.view = AppView::Reading;
        emu.load_status = LoadStatus::Loading;
        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
        ] {
            emu.state.orientation = orientation;
            emu.render(RenderKind::Page);
            let (width, height) = (emu.fb.frame_width(), emu.fb.frame_height());
            let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
            for y in 0..height {
                for x in 0..width {
                    if !emu.fb.pixel(x, y) {
                        left = left.min(x);
                        top = top.min(y);
                        right = right.max(x);
                        bottom = bottom.max(y);
                    }
                }
            }
            assert!(right > left && bottom > top, "bookplate must be visible");
            assert!(
                ((left + right) as isize - width as isize).abs() < 12,
                "bookplate must be horizontally centered: {orientation:?}"
            );
            assert!(
                top >= height / 2 - 48 && bottom <= height / 2 + 40,
                "bookplate must follow frame height: {orientation:?}"
            );
        }
    }

    #[test]
    fn stale_portrait_layout_displays_the_loading_bookplate() {
        let mut emu = WebEmulator::boot();
        emu.state.view = AppView::Reading;
        emu.state.orientation = DisplayOrientation::PortraitButtonsLeft;
        assert!(!emu.store_ready_for(0));
        emu.render(RenderKind::Page);
        let stale_frame = emu.fb.bytes().to_vec();
        emu.load_status = LoadStatus::Loading;
        emu.render(RenderKind::Page);
        assert!(
            stale_frame.as_slice() == emu.fb.bytes().as_slice(),
            "stale layout must not render old page records into the new frame"
        );
    }

    /// Build an uncompressed (stored) ZIP archive from `(path, bytes)` entries.
    fn make_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data) in entries {
            let local_off = out.len() as u32;
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = stored
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (unchecked by proto)
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_off.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let central_off = out.len() as u32;
        let central_size = central.len() as u32;
        out.extend_from_slice(&central);
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn real_epub_with_opf_css_toc_and_png_loads_and_renders() {
        let png: &[u8] = include_bytes!("../../../fixtures/images/orientation-small.png");
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Press Edition</dc:title>
    <dc:creator>Marigold Typesetter</dc:creator>
    <dc:language>en-US</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="css" href="styles/book.css" media-type="text/css"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="img1" href="images/plate.png" media-type="image/png"/>
  </manifest>
  <spine>
    <itemref idref="c1"/>
    <itemref idref="c2"/>
  </spine>
</package>"#;
        let nav = br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="toc">
      <ol>
        <li><a href="text/ch1.xhtml">I. The Beginning</a></li>
        <li><a href="text/ch2.xhtml">II. The Plate</a></li>
      </ol>
    </nav>
  </body>
</html>"#;
        let css = b".centered { text-align: center; } .em { font-style: italic; }";
        let ch1 = br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><link rel="stylesheet" href="../styles/book.css"/></head>
  <body>
    <h1>Chapter One</h1>
    <p>This is an <em>extraordinarily</em> detailed typographic paragraph designed to exercise hyphenation, inline <strong>bold emphasis</strong>, and optimal Knuth-Plass line breaking across the entire e-ink reading column.</p>
    <p class="centered">* * *</p>
    <p>Second paragraph follows the scene break without a first-line indent.</p>
  </body>
</html>"#;
        let ch2 = br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <body>
    <h1>Chapter Two</h1>
    <p><img src="../images/plate.png" alt="Orientation plate"/></p>
  </body>
</html>"#;

        let epub = make_stored_zip(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            ("OEBPS/nav.xhtml", nav),
            ("OEBPS/styles/book.css", css),
            ("OEBPS/text/ch1.xhtml", ch1),
            ("OEBPS/text/ch2.xhtml", ch2),
            ("OEBPS/images/plate.png", png),
        ]);

        let mut emu = WebEmulator::boot();
        let before_seq = emu.frame_seq;
        emu.load_epub(epub).expect("EPUB must load cleanly");

        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.last_epub_title, "Test Press Edition");
        assert_eq!(emu.last_epub_author, "Marigold Typesetter");
        assert!(emu.frame_seq > before_seq);

        let store = emu.store.as_ref().expect("store must be populated");
        assert_eq!(store.chapters.len(), 2);
        assert_eq!(store.chapters[0].title, "I. The Beginning");
        assert_eq!(store.chapters[1].title, "II. The Plate");
        assert!(store.page_count() >= 2);
        assert_eq!(emu.epubs[0].images.len(), 1);

        // Page 0 must have ink pixels drawn from chapter 1.
        let page0_ink = emu
            .rgba
            .chunks_exact(4)
            .filter(|px| px[0] == INK[0])
            .count();
        assert!(page0_ink > 200, "expected rendered text ink on page 0");

        // Advance to chapter 2 where the PNG image is dithered and blitted.
        emu.input(Button::PageNext, 100.0);
        let page1_ink = emu
            .rgba
            .chunks_exact(4)
            .filter(|px| px[0] == INK[0])
            .count();
        assert!(page1_ink > 500, "expected dithered PNG image ink on page 1");
        assert!(
            !emu.epubs[0].decoded_cache.is_empty(),
            "image should be decoded and cached"
        );
    }

    #[test]
    fn blake2s_64_matches_python_reference_vectors() {
        assert_eq!(font_studio::blake2s_64(b""), 0x9cda_80dd_788b_2aef);
        assert_eq!(font_studio::blake2s_64(b"abc"), 0x0264_ded6_2c9d_2e97);
        let mut long_input = Vec::from(&b"X4FT\x01\x00"[..]);
        for _ in 0..20 {
            long_input.extend_from_slice(b"marigold");
        }
        assert_eq!(font_studio::blake2s_64(&long_input), 0x0b66_6339_62d6_7339);
    }

    /// Construct a minimal valid TrueType font in memory with outlines for
    /// `.notdef`, `' '`, `'A'`, `'V'`, `'a'` and a `kern` pair `('A', 'V') = -120`.
    fn make_minimal_ttf() -> Vec<u8> {
        let upem: u16 = 1000;
        let num_glyphs: u16 = 5; // 0=.notdef, 1=' ', 2='A', 3='V', 4='a'

        // Helper to build a simple rectangular TrueType glyph outline.
        let rect_glyph = |x0: i16, y0: i16, x1: i16, y1: i16| -> Vec<u8> {
            let mut g = Vec::new();
            g.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours = 1
            g.extend_from_slice(&x0.to_be_bytes());
            g.extend_from_slice(&y0.to_be_bytes());
            g.extend_from_slice(&x1.to_be_bytes());
            g.extend_from_slice(&y1.to_be_bytes());
            g.extend_from_slice(&3u16.to_be_bytes()); // endPtsOfContours[0] = 3
            g.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
                                                      // 4 on-curve flags (bit 0 = 1), 16-bit delta coordinates (no short/same bits)
            g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            // x deltas: x0, (x1-x0), 0, (x0-x1)
            g.extend_from_slice(&x0.to_be_bytes());
            g.extend_from_slice(&(x1 - x0).to_be_bytes());
            g.extend_from_slice(&0i16.to_be_bytes());
            g.extend_from_slice(&(x0 - x1).to_be_bytes());
            // y deltas: y0, 0, (y1-y0), (y0-y1)
            g.extend_from_slice(&y0.to_be_bytes());
            g.extend_from_slice(&0i16.to_be_bytes());
            g.extend_from_slice(&(y1 - y0).to_be_bytes());
            g.extend_from_slice(&(y0 - y1).to_be_bytes());
            while !g.len().is_multiple_of(4) {
                g.push(0);
            }
            g
        };

        let mut glyf = Vec::new();
        let mut loca_offsets = Vec::new();
        // glyph 0: .notdef
        loca_offsets.push(glyf.len() as u32);
        glyf.extend_from_slice(&rect_glyph(100, 0, 500, 700));
        // glyph 1: space (empty outline)
        loca_offsets.push(glyf.len() as u32);
        // glyph 2: 'A'
        loca_offsets.push(glyf.len() as u32);
        glyf.extend_from_slice(&rect_glyph(50, 0, 650, 720));
        // glyph 3: 'V'
        loca_offsets.push(glyf.len() as u32);
        glyf.extend_from_slice(&rect_glyph(40, 0, 620, 720));
        // glyph 4: 'a'
        loca_offsets.push(glyf.len() as u32);
        glyf.extend_from_slice(&rect_glyph(60, 0, 520, 500));
        loca_offsets.push(glyf.len() as u32);

        // loca (long format: indexToLocFormat = 1)
        let mut loca = Vec::new();
        for off in loca_offsets {
            loca.extend_from_slice(&off.to_be_bytes());
        }

        // head (54 bytes)
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magic
        head[18..20].copy_from_slice(&upem.to_be_bytes());
        head[36..38].copy_from_slice(&0i16.to_be_bytes());
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
        head[40..42].copy_from_slice(&700i16.to_be_bytes());
        head[42..44].copy_from_slice(&800i16.to_be_bytes());
        head[50..52].copy_from_slice(&1i16.to_be_bytes()); // indexToLocFormat = 1 (u32)

        // hhea (36 bytes)
        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
        hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes()); // numberOfHMetrics

        // maxp (6 bytes v0.5 or 32 bytes v1.0)
        let mut maxp = vec![0u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
        maxp[6..8].copy_from_slice(&4u16.to_be_bytes()); // maxPoints
        maxp[8..10].copy_from_slice(&1u16.to_be_bytes()); // maxContours

        // hmtx: (advanceWidth, lsb) per glyph
        let mut hmtx = Vec::new();
        for &(adv, lsb) in &[(600u16, 100i16), (300, 0), (700, 50), (680, 40), (580, 60)] {
            hmtx.extend_from_slice(&adv.to_be_bytes());
            hmtx.extend_from_slice(&lsb.to_be_bytes());
        }

        // cmap: format 4 mapping ' '(0x20)->1, 'A'(0x41)->2, 'V'(0x56)->3, 'a'(0x61)->4
        let segs: &[(u16, u16, i16)] = &[
            (0x0020, 0x0020, 1 - 0x0020),
            (0x0041, 0x0041, 2 - 0x0041),
            (0x0056, 0x0056, 3 - 0x0056),
            (0x0061, 0x0061, 4 - 0x0061),
            (0xFFFF, 0xFFFF, 1),
        ];
        let seg_count = segs.len() as u16;
        let mut fmt4 = Vec::new();
        let fmt4_len = 16 + segs.len() * 8;
        fmt4.extend_from_slice(&4u16.to_be_bytes());
        fmt4.extend_from_slice(&(fmt4_len as u16).to_be_bytes());
        fmt4.extend_from_slice(&0u16.to_be_bytes()); // language
        fmt4.extend_from_slice(&(seg_count * 2).to_be_bytes());
        fmt4.extend_from_slice(&8u16.to_be_bytes()); // searchRange
        fmt4.extend_from_slice(&2u16.to_be_bytes()); // entrySelector
        fmt4.extend_from_slice(&2u16.to_be_bytes()); // rangeShift
        for &(_, end, _) in segs {
            fmt4.extend_from_slice(&end.to_be_bytes());
        }
        fmt4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
        for &(start, _, _) in segs {
            fmt4.extend_from_slice(&start.to_be_bytes());
        }
        for &(_, _, delta) in segs {
            fmt4.extend_from_slice(&delta.to_be_bytes());
        }
        for _ in segs {
            fmt4.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset = 0
        }
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes()); // version
        cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
        cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID Windows
        cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID Unicode BMP
        cmap.extend_from_slice(&12u32.to_be_bytes()); // subtable offset
        cmap.extend_from_slice(&fmt4);

        // kern: version 0, 1 format-0 horizontal subtable with ('A'=2, 'V'=3) -> -120
        let mut kern = Vec::new();
        kern.extend_from_slice(&0u16.to_be_bytes()); // version
        kern.extend_from_slice(&1u16.to_be_bytes()); // nTables
        kern.extend_from_slice(&0u16.to_be_bytes()); // subtable version
        kern.extend_from_slice(&20u16.to_be_bytes()); // length = 14 + 6
        kern.extend_from_slice(&0x0001u16.to_be_bytes()); // format 0 + horizontal
        kern.extend_from_slice(&1u16.to_be_bytes()); // nPairs
        kern.extend_from_slice(&6u16.to_be_bytes());
        kern.extend_from_slice(&0u16.to_be_bytes());
        kern.extend_from_slice(&0u16.to_be_bytes());
        kern.extend_from_slice(&2u16.to_be_bytes()); // left glyph 'A'
        kern.extend_from_slice(&3u16.to_be_bytes()); // right glyph 'V'
        kern.extend_from_slice(&(-120i16).to_be_bytes());

        // Assemble SFNT table directory (tags sorted alphabetically).
        let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"kern", kern),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        let num_tables = tables.len() as u16;
        let mut out = Vec::new();
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&num_tables.to_be_bytes());
        out.extend_from_slice(&128u16.to_be_bytes());
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());

        let mut data_offset = 12 + tables.len() * 16;
        let mut table_blobs = Vec::new();
        for (tag, mut blob) in tables {
            let orig_len = blob.len() as u32;
            while !blob.len().is_multiple_of(4) {
                blob.push(0);
            }
            out.extend_from_slice(&tag);
            out.extend_from_slice(&0u32.to_be_bytes()); // checksum
            out.extend_from_slice(&(data_offset as u32).to_be_bytes());
            out.extend_from_slice(&orig_len.to_be_bytes());
            data_offset += blob.len();
            table_blobs.push(blob);
        }
        for blob in table_blobs {
            out.extend_from_slice(&blob);
        }
        out
    }

    #[test]
    fn font_studio_builds_valid_x4ft_pack_and_renders_preview() {
        let ttf = make_minimal_ttf();
        let mut studio = FontStudio::new();
        assert!(studio.set_face(0, &ttf), "regular face must validate");
        assert!(studio.set_face(1, &ttf), "italic face must validate");

        assert!(
            studio.render_preview(
                800,
                480,
                font_studio::DEFAULT_THRESHOLD,
                font_studio::DEFAULT_ITALIC_THRESHOLD,
                0,
                "Studio Test"
            ),
            "preview render must succeed"
        );
        assert_eq!(studio.preview_rgba().len(), 800 * 480 * 4);
        let preview_ink = studio
            .preview_rgba()
            .chunks_exact(4)
            .filter(|px| px[0] == INK[0])
            .count();
        assert!(preview_ink > 100, "preview must draw 1-bit ink pixels");

        assert!(
            studio.build_pack(
                "Studio Serif",
                font_studio::DEFAULT_THRESHOLD,
                font_studio::DEFAULT_ITALIC_THRESHOLD
            ),
            "pack build must succeed"
        );
        let pack = studio.built_pack();

        let header = FontPackHeader::decode(pack).expect("header must decode");
        assert_eq!(header.total_len as usize, pack.len());
        assert_eq!(header.face_count, 12);
        assert_eq!(header.codepoint_count, FONT_PACK_CODEPOINT_COUNT);
        assert_eq!(header.style_bits, 0b0011); // Regular + Italic supplied
        assert_eq!(header.face_table_offset as usize, FONT_PACK_HEADER_BYTES);

        // Verify BLAKE2s pack identity hash matches build_font_pack.py convention.
        let mut hashed = pack.to_vec();
        hashed[12..20].fill(0);
        assert_eq!(font_studio::blake2s_64(&hashed), header.identity);

        // Verify display name.
        let name_start = header.name_offset as usize;
        let name_end = name_start + usize::from(header.name_len);
        let name: heapless::String<63> =
            decode_font_pack_name(header, &pack[name_start..name_end]).unwrap();
        assert_eq!(name.as_str(), "Studio Serif");

        // Verify all 12 face records (3 sizes x 4 styles) and kerning pairs.
        let expected_sizes = [
            FONT_PACK_SIZE_SMALL,
            FONT_PACK_SIZE_MEDIUM,
            FONT_PACK_SIZE_LARGE,
        ];
        for i in 0..usize::from(header.face_count) {
            let off = header.face_table_offset as usize + i * FONT_PACK_FACE_RECORD_BYTES;
            let face = FontPackFaceRecord::decode(&pack[off..off + FONT_PACK_FACE_RECORD_BYTES])
                .expect("face record must decode");
            assert_eq!(face.size_px, expected_sizes[i / 4]);
            assert_eq!(face.style, (i % 4) as u8);
            assert_eq!(face.metric_count, u32::from(FONT_PACK_CODEPOINT_COUNT));
            assert!(
                face.metrics_offset as usize + face.metric_count as usize * FONT_PACK_METRIC_BYTES
                    <= pack.len()
            );
            assert!(face.bitmap_offset as usize + face.bitmap_len as usize <= pack.len());
            assert!(face.bitmap_len > 0, "face must contain rasterized bitmaps");
            assert_eq!(face.kerning_count, 1, "AV kern pair must be exported");

            let koff = face.kerning_offset as usize;
            let kern = FontPackKerningRecord::decode(&pack[koff..koff + FONT_PACK_KERNING_BYTES])
                .expect("kerning record must decode");
            assert_eq!(kern.left, b'A' as u16);
            assert_eq!(kern.right, b'V' as u16);
            assert!(kern.adjust_fp < 0, "AV kerning must be negative");
        }
    }

    #[test]
    fn device_geometry_matches_feature_target() {
        #[cfg(not(feature = "device-x3"))]
        {
            assert_eq!((x4_width(), x4_height()), (800, 480));
        }
        #[cfg(feature = "device-x3")]
        {
            assert_eq!((x4_width(), x4_height()), (792, 528));
        }
    }

    #[test]
    fn corrupt_epub_and_corrupt_font_fail_cleanly_without_panicking() {
        let mut emu = WebEmulator::boot();
        assert!(emu.load_epub(b"not a zip at all".to_vec()).is_err());

        let mut studio = FontStudio::new();
        assert!(!studio.set_face(0, b"not a font"));
        assert!(!studio.last_error().is_empty());
        assert!(!studio.build_pack("Broken", 128, 104));
        assert!(!studio.last_error().is_empty());
    }

    #[test]
    fn loaded_epub_relayouts_cleanly_on_portrait_and_wide_margins() {
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Reflow Book</dc:title>
    <dc:creator>Author</dc:creator>
  </metadata>
  <manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
        let mut ch1 = String::from("<html><body><h1>Reflow</h1>");
        for i in 0..30 {
            ch1.push_str(&format!(
                "<p>Paragraph {i} contains enough <em>typographic</em> prose to span multiple lines and reflow cleanly when switching margins or portrait mode.</p>"
            ));
        }
        ch1.push_str("</body></html>");

        let epub = make_stored_zip(&[
            ("META-INF/container.xml", container),
            ("content.opf", opf),
            ("ch1.xhtml", ch1.as_bytes()),
        ]);

        let mut emu = WebEmulator::boot();
        emu.load_epub(epub).expect("load epub");
        let landscape_pages = emu.store.as_ref().unwrap().page_count();
        assert!(landscape_pages >= 2);

        let book_idx = emu.store_book.unwrap();
        emu.state.orientation = DisplayOrientation::PortraitButtonsLeft;
        emu.state.margins = display::font::Margins::Wide;
        assert!(!emu.store_ready_for(book_idx));
        emu.hydrate_book_metadata(book_idx);
        emu.apply_loaded_metadata(book_idx);
        emu.render(RenderKind::Page);
        assert!(emu.store_ready_for(book_idx));
        assert!(emu.store.as_ref().unwrap().page_count() >= 1);
    }

    #[test]
    fn epub_unindented_paragraphs_stay_flush_left_at_draw_time() {
        let png: &[u8] = include_bytes!("../../../fixtures/images/orientation-small.png");
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Indent Test</dc:title>
    <dc:creator>Author</dc:creator>
  </metadata>
  <manifest>
    <item id="css" href="style.css" media-type="text/css"/>
    <item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="img" href="plate.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
        let css = b".noindent { text-indent: 0; }";
        let ch1 = br#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><link rel="stylesheet" href="style.css"/></head>
  <body>
    <p>Opening paragraph before anything else in the book.</p>
    <p>Second normal paragraph should receive first-line indent when drawn.</p>
    <p class="noindent">Explicit text-indent zero paragraph must stay flush left and never overflow the right margin even on long lines of prose.</p>
    <pre>Preformatted code line stays flush left without first-line indent.</pre>
    <p><img src="plate.png" alt="Plate"/></p>
    <p>Post-image paragraph must also stay flush left at draw time.</p>
  </body>
</html>"#;

        let epub = make_stored_zip(&[
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            ("OEBPS/style.css", css),
            ("OEBPS/ch1.xhtml", ch1),
            ("OEBPS/plate.png", png),
        ]);

        let mut emu = WebEmulator::boot();
        emu.load_epub(epub).expect("load epub");
        let store = emu.store.as_ref().unwrap();
        let page_box = ReadingBlocks::page_box(store);
        let settings = store.type_settings();

        let find_block = |needle: &str| {
            (0..store.block_count())
                .find(|&i| store.block_text(i).contains(needle))
                .unwrap_or_else(|| panic!("missing block containing {needle:?}"))
        };

        let normal_idx = find_block("Second normal paragraph");
        let noindent_idx = find_block("Explicit text-indent zero");
        let pre_idx = find_block("Preformatted code line");
        let post_img_idx = find_block("Post-image paragraph");

        assert!(
            ui::reading::block_first_line_indent(store, normal_idx) > 0,
            "normal second paragraph should be indented"
        );
        assert_eq!(
            ui::reading::block_first_line_indent(store, noindent_idx),
            0,
            "CSS text-indent: 0 paragraph must not be indented at draw time"
        );
        assert_eq!(
            ui::reading::block_first_line_indent(store, pre_idx),
            0,
            "<pre> block must not be indented at draw time"
        );
        assert_eq!(
            ui::reading::block_first_line_indent(store, post_img_idx),
            0,
            "post-image paragraph must not be indented at draw time"
        );

        // No wrapped text block may overflow the right margin after adding its draw-time indent.
        let column_width = page_box.right - page_box.left;
        for i in 0..store.block_count() {
            let rec = store.block(i).unwrap();
            if rec.is_image() {
                continue;
            }
            let indent = ui::reading::block_first_line_indent(store, i);
            let ink_w = ui::reading::styled_text_ink_width(
                store.block_text(i),
                settings,
                store.block_style(i),
            );
            assert!(
                indent + ink_w <= column_width,
                "block {i} overflows column: indent={indent}, ink_w={ink_w}, column={column_width}, text={:?}",
                store.block_text(i)
            );
        }
    }

    #[test]
    fn small_images_stay_in_their_sentence_and_drop_caps_open_theirs() {
        let png: &[u8] = include_bytes!("../../../fixtures/images/inline-symbol.png");
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Inline</dc:title><dc:creator>A</dc:creator></metadata>
  <manifest>
    <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
    <item id="img" href="a.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
        let ch1 = br#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
    <p>First paragraph.</p>
    <div class="figleft"><img src="a.png" alt="O"/></div>
    <p>N a given line (<img src="a.png" alt="line"/>), describe a triangle.</p>
    <p><img src="a.png" alt="Alone"/></p>
    <div class="figleft"><img src="a.png" alt="T"/></div>
    <h2>Heading</h2>
  </body></html>"#;
        let mut emu = WebEmulator::boot();
        emu.load_epub(make_stored_zip(&[
            ("META-INF/container.xml", container),
            ("content.opf", opf),
            ("c1.xhtml", ch1),
            ("a.png", png),
        ]))
        .expect("load epub");
        let store = emu.store.as_ref().unwrap();
        let at = (0..store.block_count())
            .find(|&i| store.block_text(i).contains("given"))
            .expect("the sentence");
        let line = store.block(at).unwrap();
        assert!(line.has_inline_images() && !line.is_image());
        assert_eq!(ui::reading::block_first_line_indent(store, at), 0);
        // The initial starts its word and the image its bracket.
        let text = store.block_text(at);
        assert!(text.starts_with(proto::image::token::IMAGE_TOKEN_MARK));
        assert!(text[proto::image::token::INLINE_IMAGE_TOKEN_BYTES..].starts_with("N a"));
        assert!(text.contains("(\u{FFFC}"));
        // One alone in its paragraph is a block, and so is an initial no word follows.
        let blocks = (0..store.block_count())
            .filter(|&i| store.block(i).unwrap().is_image())
            .count();
        assert_eq!(blocks, 2);
    }

    #[test]
    fn mount_epub_preserves_view_book_and_page_across_restore() {
        let make_book = |title: &str, paras: usize| {
            let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
            let opf = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:creator>Author</dc:creator>
  </metadata>
  <manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#
            );
            let mut ch1 = format!("<html><body><h1>{title}</h1>");
            for i in 0..paras {
                ch1.push_str(&format!(
                    "<p>Paragraph {i} has enough prose to span several pages cleanly across device geometry switches.</p>"
                ));
            }
            ch1.push_str("</body></html>");
            make_stored_zip(&[
                ("META-INF/container.xml", container),
                ("content.opf", opf.as_bytes()),
                ("ch1.xhtml", ch1.as_bytes()),
            ])
        };

        let epub1 = make_book("First Dropped", 35);
        let epub2 = make_book("Second Dropped", 35);

        let mut emu = WebEmulator::boot();
        let idx1 = emu.mount_epub(epub1).expect("mount epub1");
        let idx2 = emu.mount_epub(epub2).expect("mount epub2");
        assert_eq!(idx1 as usize, SHELF.len());
        assert_eq!(idx2 as usize, SHELF.len() + 1);
        // Mounting must not hijack view or active book.
        assert_eq!(emu.state.view, AppView::Home);
        assert_eq!(emu.state.book_id, ReaderSource::sd(0).book_id());

        // Restore directly to page 2 of epub2 in Reading view (simulating X4 -> X3 switch).
        let mut snap = [0u32; 12];
        snap[0] = ReaderSource::sd(idx2).book_id();
        snap[2] = 2;
        emu.restore(snap);
        emu.set_view_state(AppView::Reading as u32, 0, false);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.book_id, ReaderSource::sd(idx2).book_id());
        assert_eq!(emu.state.page, 2);
        assert_eq!(emu.shelf_len(), SHELF.len() + 2);
    }

    #[test]
    fn an_edition_takes_the_built_in_books_place() {
        let book = &SHELF[0];
        for (title, same) in [
            (book.title, true),
            ("Alice in Wonderland, Illustrated", true),
            ("Alice in Wonderlands", false),
            ("Alice", false),
        ] {
            assert_eq!(is_edition_of(book, title, book.author), same, "{title}");
        }
        assert!(!is_edition_of(book, book.title, "Someone Else"));

        let opf = format!(
            r#"<package xmlns="http://www.idpf.org/2007/opf" xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>{}, Illustrated</dc:title><dc:creator>{}</dc:creator></metadata><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#,
            book.title, book.author
        );
        let bytes = make_stored_zip(&[
            ("META-INF/container.xml", br#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="b.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#),
            ("b.opf", opf.as_bytes()),
            ("c.xhtml", b"<html><body><h1>One</h1><p>Down the rabbit-hole.</p></body></html>"),
        ]);
        let mut emu = WebEmulator::boot();
        assert_eq!(emu.mount_epub(bytes), Ok(0));
        assert_eq!(emu.shelf_len(), SHELF.len());
        assert_eq!(
            book_meta_of(&emu.editions, &emu.epubs, 0).0,
            "Alice in Wonderland, Illustrated"
        );
        emu.hydrate_book_metadata(0);
        assert_eq!(emu.store.as_ref().unwrap().chapters.len(), 1);
    }

    #[test]
    fn huge_block_list_caps_cleanly_at_u16_max_without_wrapping() {
        let count = books::MAX_BOOK_BLOCKS + 50;
        let blocks: Vec<books::Block> = (0..count)
            .map(|i| books::Block {
                record: proto::cache::BlockRecord {
                    text_offset: 0,
                    text_len: 1,
                    line_count: 1,
                    role: proto::text::TextRole::Body,
                    style: proto::text::FontStyle::Regular,
                    align: proto::text::TextAlign::Left,
                    image_height: 0,
                },
                text: "x".to_string(),
                style: display::font::FontStyle::Regular,
                page_break_before: false,
                paragraph_end: true,
                paragraph_start: i == 0,
            })
            .collect();
        let chapters = vec![
            books::Chapter {
                title: "Start".into(),
                start_page: 0,
            },
            books::Chapter {
                title: "PastCap".into(),
                start_page: 0,
            },
        ];
        let store = BookStore::from_prewrapped_blocks(
            blocks,
            chapters,
            &[0, books::MAX_BOOK_BLOCKS + 10],
            TypeSettings::DEFAULT,
            false,
        );
        assert_eq!(store.block_count(), books::MAX_BOOK_BLOCKS);
        assert_eq!(store.chapters.len(), 1);
        assert!(store.pages.len() > 100);
        // Verify strictly monotonic first_block (no u16 wraparound).
        for win in store.pages.windows(2) {
            assert!(
                win[1].first_block > win[0].first_block,
                "page first_block must strictly increase"
            );
        }
    }

    #[test]
    fn corrupt_gpos_format2_and_overflow_offsets_never_hang_or_panic() {
        let mut interesting = std::collections::HashMap::new();
        interesting.insert(2u16, vec![b'A' as u16]);
        interesting.insert(3u16, vec![b'V' as u16]);

        // Crafted GPOS table with LookupType 2 (PairPos Format 2 claiming 65535 x 65535 classes)
        // and LookupType 9 (ExtensionPos with u32::MAX offset).
        let mut gpos = Vec::new();
        // Header (10 bytes): version 1.0, scriptList=10, featureList=10, lookupList=26
        gpos.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        gpos.extend_from_slice(&10u16.to_be_bytes()); // scriptList
        gpos.extend_from_slice(&10u16.to_be_bytes()); // featureList at 10
        gpos.extend_from_slice(&26u16.to_be_bytes()); // lookupList at 26
                                                      // FeatureList at 10 (8 bytes): 1 feature 'kern' at +8 -> offset 18
        gpos.extend_from_slice(&1u16.to_be_bytes());
        gpos.extend_from_slice(b"kern");
        gpos.extend_from_slice(&8u16.to_be_bytes());
        // Feature at 18 (8 bytes): params=0, lookupCount=2, indices=[0, 1]
        gpos.extend_from_slice(&0u16.to_be_bytes());
        gpos.extend_from_slice(&2u16.to_be_bytes());
        gpos.extend_from_slice(&0u16.to_be_bytes());
        gpos.extend_from_slice(&1u16.to_be_bytes());
        assert_eq!(gpos.len(), 26);
        // LookupList at 26: lookupCount=2, off0=6 (at 32), off1=32 (at 58)
        gpos.extend_from_slice(&2u16.to_be_bytes());
        gpos.extend_from_slice(&6u16.to_be_bytes());
        gpos.extend_from_slice(&32u16.to_be_bytes());
        // Lookup 0 at 32: type=2, flag=0, subCount=1, subOff=8 (at 40)
        gpos.extend_from_slice(&2u16.to_be_bytes());
        gpos.extend_from_slice(&0u16.to_be_bytes());
        gpos.extend_from_slice(&1u16.to_be_bytes());
        gpos.extend_from_slice(&8u16.to_be_bytes());
        // PairPos Format 2 at 40 (18 bytes): fmt=2, cov=16, vf1=4, vf2=0, cd1=16, cd2=16, c1=65535, c2=65535
        gpos.extend_from_slice(&2u16.to_be_bytes());
        gpos.extend_from_slice(&16u16.to_be_bytes());
        gpos.extend_from_slice(&4u16.to_be_bytes());
        gpos.extend_from_slice(&0u16.to_be_bytes());
        gpos.extend_from_slice(&16u16.to_be_bytes());
        gpos.extend_from_slice(&16u16.to_be_bytes());
        gpos.extend_from_slice(&u16::MAX.to_be_bytes());
        gpos.extend_from_slice(&u16::MAX.to_be_bytes());
        gpos.extend_from_slice(&0u16.to_be_bytes());
        assert_eq!(gpos.len(), 58);
        // Lookup 1 at 58: type=9 (Extension), flag=0, subCount=1, subOff=8 (at 66)
        gpos.extend_from_slice(&9u16.to_be_bytes());
        gpos.extend_from_slice(&0u16.to_be_bytes());
        gpos.extend_from_slice(&1u16.to_be_bytes());
        gpos.extend_from_slice(&8u16.to_be_bytes());
        // ExtensionPos at 66: fmt=1, extType=2, extOff=u32::MAX (would wrap usize on wasm32)
        gpos.extend_from_slice(&1u16.to_be_bytes());
        gpos.extend_from_slice(&2u16.to_be_bytes());
        gpos.extend_from_slice(&u32::MAX.to_be_bytes());

        let result = font_studio::parse_gpos_table_for_test(&gpos, &interesting);
        assert!(result.is_empty());
    }

    #[test]
    fn nbsp_stays_glued_long_url_wraps_and_container_comment_ignored() {
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <!-- <rootfile full-path="WRONG/ignored.opf" media-type="application/oebps-package+xml"/> -->
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Polish Check</dc:title>
    <dc:creator>Author</dc:creator>
  </metadata>
  <manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
        let ch1 = "<?xml version=\"1.0\" encoding=\"utf-8\"?>
<html xmlns=\"http://www.w3.org/1999/xhtml\"><body>
<p>See Chapter&nbsp;1 for details at https://example.com/very/long/unbreakable/url/path/without/any/spaces/whatsoever/that/must/character/wrap/cleanly/inside/the/column/width/without/clipping.</p>
</body></html>";

        let epub = make_stored_zip(&[
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            ("OEBPS/ch1.xhtml", ch1.as_bytes()),
        ]);

        let mut emu = WebEmulator::boot();
        emu.load_epub(epub)
            .expect("container.xml comment must not break OPF loading");
        let store = emu.store.as_ref().unwrap();
        let all_lines: Vec<&str> = (0..store.block_count())
            .map(|i| store.block_text(i))
            .collect();
        assert!(
            all_lines.iter().any(|l| l.contains("Chapter\u{00A0}1")),
            "U+00A0 non-breaking space must stay glued inside token: {all_lines:?}"
        );
        assert!(
            all_lines.len() >= 2,
            "overlong URL must wrap across multiple lines: {all_lines:?}"
        );

        let page_box = ReadingBlocks::page_box(store);
        let max_col = page_box.right - page_box.left;
        let settings = store.type_settings();
        for i in 0..store.block_count() {
            let indent = ui::reading::block_first_line_indent(store, i);
            let w = ui::reading::styled_text_ink_width(
                store.block_text(i),
                settings,
                store.block_style(i),
            );
            assert!(
                indent + w <= max_col,
                "line {i} overflowed column ({indent} + {w} > {max_col}): {:?}",
                store.block_text(i)
            );
        }
    }

    #[test]
    fn library_renders_clean_titles_across_open_and_return() {
        let mut emu = WebEmulator::boot();
        emu.input(Button::Confirm, 0.0);
        emu.tick(OPEN_BOOK_MS + 10.0);
        for step in 1..=5 {
            emu.input(Button::Next, OPEN_BOOK_MS + 100.0 * step as f64);
        }
        emu.input(Button::Back, 2000.0);
        emu.input(Button::Back, 2100.0);
        assert_eq!(emu.state.view, AppView::Library);
    }
}
