//! The next page, drawn and loaded into the panel ahead of the press that
//! asks for it.
//!
//! "BW RAM" below is the panel's new-frame plane: BW RAM on the X4's
//! SSD1677, DTM2 on the X3's UC8253 (`display_flush::stage_frame`), and
//! RED RAM the previous-frame plane (DTM1 there).
//!
//! A page turn used to render the page (about 40 ms) and stream it into
//! BW RAM (16 ms) between the press and the start of the 421 ms waveform.
//! Once a reading page has settled, and RED RAM holds it again, the app
//! task predicts the render a Next press would send
//! (`ReaderState::next_page_request`) and offers it with
//! `DisplayCommand::StageNext`. The display task draws that page into `fb`
//! and writes it to BW RAM, the frame on screen staying in `prev_fb` and
//! RED RAM. When the press's render arrives and is for the same frame, the
//! task starts the refresh at once (`display_flush::flush_staged`).
//!
//! Both built-in faces and SD-card custom font packs are staged (pages with
//! images stay with their own render). Custom-font staging checks
//! `BUTTON_PRESSES` before each line and each BW band so a press is never
//! held up, while also warming the persistent glyph bitmap cache ahead of
//! the turn.
//!
//! The same frame means three things, all checked when the render arrives:
//!
//! - The request's [`app_core::ReadingPageKey`] equals the staged one.
//! - The store's page-scoped [`ReaderStore::page_fingerprint`] equals the one
//!   taken when the page was staged, covering every field rendering that page
//!   (body + footer) reads while ignoring unrelated background spines being
//!   prepared for later chapters.
//! - `fb` and BW RAM still hold what staging wrote. They are written only
//!   by renders, the loading plate and the sleep screen, each of which
//!   drops the stage ([`NextPage::forget`] or [`NextPage::take`]), and by
//!   staging itself.

#[path = "next_page/state.rs"]
mod state;

use crate::custom_font::{BitmapCache, MetricCache};
use crate::display_flush::{self, Epd};
use crate::reader_store::ReaderStore;
use crate::{BUTTON_PRESSES, DISPLAY_COMMANDS, STORAGE_COMMANDS};
use app_core::RenderRequest;
use core::sync::atomic::Ordering;
use display::fb::Framebuffer;
use embassy_time::Instant;
use esp_hal::gpio::Output;

pub(crate) use state::StageUse;
use state::{StageState, Staged};

/// A `BUTTON_PRESSES` reading.
#[derive(Clone, Copy)]
struct Presses(u32);

impl Presses {
    /// No press since this reading.
    fn current(self) -> bool {
        BUTTON_PRESSES.load(Ordering::Relaxed) == self.0
    }
}

pub(crate) struct NextPage {
    state: StageState,
}

impl NextPage {
    pub(crate) const fn new() -> Self {
        Self {
            state: StageState::new(),
        }
    }

    /// `DisplayCommand::StageNext`.
    pub(crate) fn offer(&mut self, request: RenderRequest, presses: u32) {
        self.state.offer(request, presses);
    }

    /// `fb` or BW RAM now hold something else (the loading plate, the
    /// sleep screen), or the reader has left: drop the stage and the offer.
    pub(crate) fn forget(&mut self) {
        self.state.forget();
    }

    /// An idle preparation step ran and may have changed the store. Keep the
    /// staged page whenever its page-scoped fingerprint still matches (true
    /// for background spines outside this page's section/chapter), and drop
    /// it immediately if the staged page's own data moved or a press arrived.
    pub(crate) fn idle_ran(&mut self, store: &ReaderStore) {
        let current_presses = BUTTON_PRESSES.load(Ordering::Relaxed);
        self.state
            .idle_ran(current_presses, |page| store.page_fingerprint(page));
    }

    /// Whether there is staging to do once the task is quiet.
    pub(crate) fn due(&self, idle_pending: bool) -> bool {
        self.state.due(idle_pending)
    }

    /// A render arrived: whether `fb` and BW RAM already hold the frame it
    /// would draw. Either way the stage and the offer are spent, since the
    /// render's flush (or its own draw) replaces them. `panel_ready` says
    /// the controller is initialised, so its RAM is what staging left.
    pub(crate) fn take(
        &mut self,
        request: RenderRequest,
        store: &ReaderStore,
        panel_ready: bool,
    ) -> StageUse {
        self.state
            .take(request, panel_ready, |page| store.page_fingerprint(page))
    }

    /// Stage the offered page if it can be: draw it into `fb` and write it
    /// to BW RAM. `panel_ready` says the panel shows a settled frame that
    /// RED RAM and `prev_fb` both hold. False when the panel did not take
    /// the write, so the caller stops trusting RED RAM as well.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stage(
        &mut self,
        epd: &mut Epd,
        sd_cs: &mut Output<'static>,
        fb: &mut Framebuffer,
        store: &ReaderStore,
        font_metrics: &mut MetricCache,
        font_bitmaps: &mut BitmapCache,
        panel_ready: bool,
    ) -> bool {
        let Some(drawn) = self.draw(
            epd,
            sd_cs,
            fb,
            store,
            font_metrics,
            font_bitmaps,
            panel_ready,
        ) else {
            return true;
        };
        let started = Instant::now();
        let written = display_flush::stage_frame(epd, fb, || {
            drawn.presses.current() && DISPLAY_COMMANDS.is_empty() && STORAGE_COMMANDS.is_empty()
        })
        .await;
        let bw_ms = started.elapsed().as_millis();
        let ok = matches!(written, Ok(true));
        if ok {
            self.state.staged = Some(drawn.staged);
        } else if written.is_err() || !drawn.presses.current() {
            // A press moved the reader on, or the panel failed the write;
            // a command alone leaves the offer to be staged again once the
            // task is quiet.
            self.state.offer = None;
        }
        esp_println::println!(
            "bench: stage page={} ok={} step=bw render_ms={} digest_us={} bw_ms={} t_ms={}",
            drawn.staged.page.page,
            ok,
            drawn.render_ms,
            drawn.digest_us,
            bw_ms,
            Instant::now().as_millis(),
        );
        written.is_ok()
    }

    /// The synchronous half of [`Self::stage`]: the checks and the draw.
    /// Out of line, so the display task's future does not carry the page
    /// draw's frame or the offer across the BW write.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        epd: &mut Epd,
        sd_cs: &mut Output<'static>,
        fb: &mut Framebuffer,
        store: &ReaderStore,
        font_metrics: &mut MetricCache,
        font_bitmaps: &mut BitmapCache,
        panel_ready: bool,
    ) -> Option<Drawn> {
        let offer = self.state.offer.take()?;
        let key = offer.request.reading_page_key()?;
        let presses = Presses(offer.presses);
        if !presses.current() {
            return None;
        }
        self.state.offer = Some(offer);
        self.state.staged = None;
        let reason = if !panel_ready {
            Some("panel")
        } else if !crate::views::page_can_be_staged(offer.request, store) {
            Some("page")
        } else {
            None
        };
        if let Some(reason) = reason {
            // Not this page; the next settled render offers another.
            self.state.offer = None;
            esp_println::println!(
                "bench: stage page={} ok=false step=check reason={}",
                key.page,
                reason
            );
            return None;
        }
        let started = Instant::now();
        let finished = if crate::views::custom_face_on_card(offer.request, store) {
            crate::sd_session::with_root(epd, sd_cs, |root| {
                crate::views::render_custom_sd_reading_while(
                    fb,
                    offer.request,
                    store,
                    font_metrics,
                    font_bitmaps,
                    root,
                    || presses.current(),
                )
            })
            .unwrap_or(false)
        } else {
            crate::views::render_sd_reading_while(fb, offer.request, store, || presses.current())
        };
        if !finished {
            self.state.offer = None;
            esp_println::println!(
                "bench: stage page={} ok=false step=render render_ms={} t_ms={}",
                key.page,
                started.elapsed().as_millis(),
                Instant::now().as_millis(),
            );
            return None;
        }
        let render_ms = started.elapsed().as_millis();
        let digest_start = Instant::now();
        let fingerprint = store.page_fingerprint(key.page);
        Some(Drawn {
            presses,
            staged: Staged {
                page: key,
                store: fingerprint,
            },
            render_ms,
            digest_us: digest_start.elapsed().as_micros(),
        })
    }
}

/// A page drawn into `fb`, waiting for its BW write.
struct Drawn {
    presses: Presses,
    staged: Staged,
    render_ms: u64,
    /// What one store fingerprint took, the cost a press's check adds.
    digest_us: u64,
}

/// Bench builds: after a staged page is shown, draw the same request
/// fresh into `fb` (free once RED RAM is prestaged from it) and compare
/// it with `prev_fb`, which holds the staged frame the panel now shows.
/// Gives way to a press like staging does.
#[cfg(feature = "bench-serial")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_staged(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    fb: &mut Framebuffer,
    prev_fb: &Framebuffer,
    request: RenderRequest,
    store: &ReaderStore,
    font_metrics: &mut MetricCache,
    font_bitmaps: &mut BitmapCache,
) {
    let presses = Presses(BUTTON_PRESSES.load(Ordering::Relaxed));
    let started = Instant::now();
    let has_images = crate::views::reader_page_has_images(request, store);
    let custom = crate::views::custom_face_on_card(request, store);
    let finished = if custom {
        crate::sd_session::with_root(epd, sd_cs, |root| {
            crate::views::render_custom_sd_reading_while(
                fb,
                request,
                store,
                font_metrics,
                font_bitmaps,
                root,
                || presses.current(),
            )
        })
        .unwrap_or(false)
    } else {
        crate::views::render_sd_reading_while(fb, request, store, || presses.current())
    };
    if !finished {
        esp_println::println!(
            "bench: stage_check page={} done=false t_ms={}",
            request.page,
            Instant::now().as_millis(),
        );
        return;
    }
    let first_diff = fb
        .bytes()
        .iter()
        .zip(prev_fb.bytes())
        .position(|(fresh, staged)| fresh != staged);
    esp_println::println!(
        "bench: stage_check page={} done=true match={} first_diff={} card={} check_ms={} t_ms={}",
        request.page,
        first_diff.is_none() && !has_images,
        first_diff.map_or(-1, |at| at as i64),
        custom || has_images,
        started.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
}
