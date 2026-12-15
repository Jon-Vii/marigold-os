//! UC8253 flush backend — Xteink X3. Ported from CrossPoint's production
//! `Uc8253X3Driver` (MIT), BW path only (no grayscale reader here).
//!
//! Plane model: DTM1 holds the "old" frame, DTM2 the "new". A `Fast` turn
//! diffs DTM2 against DTM1 with the turbo bank; `Full` writes a white-DTM1
//! baseline then a settle pass; `FastClean` scrubs every pixel to target
//! with the absolute half bank. As on the X4, `prestage_previous` stages
//! the just-shown frame into the old plane (DTM1) off the page-turn
//! critical path, so the next `Fast` finds its diff base already loaded —
//! `flush`'s `prev_staged` says whether that happened. `stage_frame`
//! writes the next page into the new plane (DTM2) while the reader reads
//! (`crate::next_page`), and `flush_staged` then refreshes without
//! streaming it again.
//!
//! UNVERIFIED on hardware (plan Phase 6): the two-phase BUSY timing, panel
//! orientation, and whether the ported waveforms hold at the chosen SPI
//! clock are all first-boot iteration points.

use super::{Epd, PanelError};
use display::epd::uc8253::fill_transformed_band;
use display::epd::uc8253::{
    bank_for, flush_plan, sleep_plan, FlushStep, FrameSource, LutBank, RamPlane, SleepStep,
    CDI_INTERVAL, CMD_DATA_STOP, CMD_DEEP_SLEEP, CMD_DISPLAY_REFRESH, CMD_DTM1, CMD_DTM2,
    CMD_LUT_BB, CMD_LUT_BW, CMD_LUT_VCOM, CMD_LUT_WB, CMD_LUT_WW, CMD_POWER_OFF, CMD_POWER_ON,
    CMD_VCOM_DATA_INTERVAL, DEEP_SLEEP_CHECK, INIT_SEQUENCE, PRESTAGE_STEPS, STAGE_NEW_STEPS,
};
use display::epd::{RefreshMode, SpiOp};
use display::fb::Framebuffer;
use display::{BAND_BYTES, BAND_ROWS, HEIGHT, ROW_BYTES};
use embassy_time::{Instant, Timer};
// riscv32imc has no CAS; portable-atomic provides plain load/store here.
use portable_atomic::{AtomicBool, Ordering};

/// Mirrors the controller's charge-pump state (`_isScreenOn`). The panel is
/// left powered between page turns for speed; only `sleep_panel` powers it
/// down. `init_panel` resets it to off. Single writer (the display task).
static SCREEN_POWERED: AtomicBool = AtomicBool::new(false);

pub(crate) async fn init_panel(epd: &mut Epd) -> Result<(), PanelError> {
    // Bring-up probe: a live UC8253 twitches BUSY across a hardware reset;
    // a line that reads high at every sample never left power-up, which is
    // a board/RST problem, not a command-stream one.
    esp_println::println!("display: x3 busy pre-reset high={:?}", epd.busy_is_high());
    epd.reset().await;
    esp_println::println!("display: x3 busy post-reset high={:?}", epd.busy_is_high());
    // The X3 needs an extra settle after reset beyond the shared pulse.
    Timer::after_millis(50).await;

    for op in INIT_SEQUENCE {
        if let SpiOp::Command { cmd, data } = *op {
            epd.command(cmd, data).await?;
        }
    }
    esp_println::println!("display: x3 busy post-init high={:?}", epd.busy_is_high());

    // UC8253 has no auto RAM clear; whiten both planes so the first
    // differential diffs against white rather than power-on garbage.
    fill_plane(epd, CMD_DTM1, 0xFF).await?;
    epd.command(CMD_DATA_STOP, &[]).await?;
    fill_plane(epd, CMD_DTM2, 0xFF).await?;
    epd.command(CMD_DATA_STOP, &[]).await?;

    SCREEN_POWERED.store(false, Ordering::Relaxed);
    esp_println::println!("display: x3 init done");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn flush(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
    _screen_on: bool,
    mode: RefreshMode,
    prev_staged: bool,
    _quick_allowed: bool,
) -> Result<(), PanelError> {
    flush_with(epd, fb, prev_fb, tx_band, mode, prev_staged, false).await
}

/// [`flush`] for a frame [`stage_frame`] already wrote to the new plane:
/// a Fast turn only loads its bank (and the old plane, if it wasn't
/// prestaged) before the refresh. Full and FastClean, and an unpowered
/// Fast promoted to FastClean, write their planes as always. The X3 has no
/// quick waveform, so `quick_allowed` changes nothing here.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn flush_staged(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
    _screen_on: bool,
    mode: RefreshMode,
    prev_staged: bool,
    _quick_allowed: bool,
) -> Result<(), PanelError> {
    flush_with(epd, fb, prev_fb, tx_band, mode, prev_staged, true).await
}

async fn flush_with(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
    mode: RefreshMode,
    prev_staged: bool,
    new_staged: bool,
) -> Result<(), PanelError> {
    let plan = flush_plan(
        mode,
        SCREEN_POWERED.load(Ordering::Relaxed),
        prev_staged,
        new_staged,
    );
    esp_println::println!(
        "display: x3 flush requested={:?} effective={:?} new_staged={}",
        plan.requested_mode,
        plan.effective_mode,
        new_staged
    );
    execute_steps(
        epd,
        fb,
        prev_fb,
        tx_band,
        plan.effective_mode,
        plan.steps,
        &mut || true,
    )
    .await
    .map(|_| ())
}

/// Write `fb` into the new plane (DTM2) ahead of the refresh that will
/// show it ([`STAGE_NEW_STEPS`]), asking `go_on` before each band.
/// Ok(false) when it said no: the plane is then part written, which no
/// flush relies on, since every plan but a staged Fast writes it in full.
/// The transfer still ends with its DATA_STOP.
pub(crate) async fn stage_frame(
    epd: &mut Epd,
    fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
    mut go_on: impl FnMut() -> bool,
) -> Result<bool, PanelError> {
    execute_steps(
        epd,
        fb,
        fb,
        tx_band,
        RefreshMode::Fast,
        STAGE_NEW_STEPS,
        &mut go_on,
    )
    .await
}

/// Stage the just-shown frame into DTM1 ("old" RAM) so the next fast turn's
/// diff base is loaded off the critical path. The X4's `prestage_previous`
/// analogue (RED RAM there, DTM1 here).
pub(crate) async fn prestage_previous(
    epd: &mut Epd,
    fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
) -> Result<(), PanelError> {
    execute_steps(
        epd,
        fb,
        fb,
        tx_band,
        RefreshMode::Fast,
        PRESTAGE_STEPS,
        &mut || true,
    )
    .await
    .map(|_| ())
}

/// X3 idle booster power-down is intentionally disabled until verified on
/// X3 hardware; keep the panel state and refresh paths untouched on X3.
pub(crate) fn booster_on() -> bool {
    false
}

pub(crate) async fn power_down_idle(_epd: &mut Epd) -> Result<(), PanelError> {
    Ok(())
}

pub(crate) async fn sleep_panel(epd: &mut Epd) -> Result<(), PanelError> {
    let start = Instant::now();
    esp_println::println!(
        "bench: sleep phase=power_down_start t_ms={}",
        start.as_millis()
    );
    for step in sleep_plan(SCREEN_POWERED.load(Ordering::Relaxed)) {
        match step {
            SleepStep::PowerOff => power_off(epd, start).await?,
            SleepStep::DeepSleep => {
                epd.command(CMD_DEEP_SLEEP, &[DEEP_SLEEP_CHECK]).await?;
                esp_println::println!(
                    "bench: sleep phase=deep_sleep elapsed_ms={} t_ms={}",
                    start.elapsed().as_millis(),
                    Instant::now().as_millis()
                );
            }
        }
    }
    Ok(())
}

/// Run `steps`, asking `go_on` before each band of a framebuffer write.
/// Ok(false) when it said no: the steps after the stopped write are
/// skipped, all but DATA_STOP, so the transfer still ends cleanly.
async fn execute_steps(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
    mode: RefreshMode,
    steps: &[FlushStep],
    go_on: &mut dyn FnMut() -> bool,
) -> Result<bool, PanelError> {
    let mut finished = true;
    for step in steps {
        if !finished && *step != FlushStep::DataStop {
            continue;
        }
        match *step {
            FlushStep::LoadBank(mode) => {
                let (bank, cdi) = bank_for(mode);
                load_bank(epd, cdi, bank).await?;
            }
            FlushStep::WritePlane { plane, source } => {
                let command = match plane {
                    RamPlane::Old => CMD_DTM1,
                    RamPlane::New => CMD_DTM2,
                };
                finished = match source {
                    FrameSource::White => {
                        fill_plane(epd, command, 0xFF).await?;
                        true
                    }
                    FrameSource::Current => send_plane(epd, command, fb, tx_band, go_on).await?,
                    FrameSource::Previous => {
                        send_plane(epd, command, prev_fb, tx_band, go_on).await?
                    }
                };
            }
            FlushStep::DataStop => epd.command(CMD_DATA_STOP, &[]).await?,
            FlushStep::PowerOn => power_on(epd).await?,
            FlushStep::DisplayRefresh => display_refresh(epd, mode).await?,
            FlushStep::DelayMs(ms) => Timer::after_millis(u64::from(ms)).await,
        }
    }
    Ok(finished)
}

async fn power_on(epd: &mut Epd) -> Result<(), PanelError> {
    epd.command(CMD_POWER_ON, &[]).await?;
    let (low, ms) = epd.wait_two_phase().await?;
    esp_println::println!(
        "display: x3 PON busy_low={} {}ms level_high={:?}",
        low,
        ms,
        epd.busy_is_high()
    );
    SCREEN_POWERED.store(true, Ordering::Relaxed);
    Ok(())
}

async fn display_refresh(epd: &mut Epd, mode: RefreshMode) -> Result<(), PanelError> {
    let start = Instant::now();
    epd.command(CMD_DISPLAY_REFRESH, &[]).await?;
    #[cfg(feature = "bench-serial")]
    crate::light_sleep::trace::activate();
    let (low, ms) = epd.wait_two_phase().await?;
    #[cfg(feature = "bench-serial")]
    crate::light_sleep::trace::refresh(ms);
    esp_println::println!(
        "display: x3 DRF busy_low={} {}ms level_high={:?}",
        low,
        ms,
        epd.busy_is_high()
    );
    esp_println::println!(
        "bench: refresh mode={:?} busy_ms={} busy_low={} elapsed_ms={} screen_on={} t_ms={}",
        mode,
        ms,
        low,
        start.elapsed().as_millis(),
        SCREEN_POWERED.load(Ordering::Relaxed),
        Instant::now().as_millis(),
    );
    Ok(())
}

async fn power_off(epd: &mut Epd, start: Instant) -> Result<(), PanelError> {
    epd.command(CMD_POWER_OFF, &[]).await?;
    let (low, ms) = epd.wait_two_phase().await?;
    esp_println::println!("display: x3 POF busy_low={} {}ms", low, ms);
    esp_println::println!(
        "bench: sleep phase=power_off busy_ms={} busy_low={} elapsed_ms={} t_ms={}",
        ms,
        low,
        start.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
    SCREEN_POWERED.store(false, Ordering::Relaxed);
    Ok(())
}

async fn load_bank(epd: &mut Epd, cdi0: u8, bank: &LutBank) -> Result<(), PanelError> {
    epd.command(CMD_VCOM_DATA_INTERVAL, &[cdi0, CDI_INTERVAL])
        .await?;
    epd.command(CMD_LUT_VCOM, bank.vcom).await?;
    epd.command(CMD_LUT_WW, bank.ww).await?;
    epd.command(CMD_LUT_BW, bank.bw).await?;
    epd.command(CMD_LUT_WB, bank.wb).await?;
    epd.command(CMD_LUT_BB, bank.bb).await?;
    Ok(())
}

/// Stream one framebuffer into a RAM plane, band by band, in the panel's
/// row order (the shared band transform applies the X3's vertical flip).
///
/// Deliberately does NOT send DATA_STOP: the hardware-proven reference
/// never puts one between a DTM2 write and the refresh that displays it —
/// only after DTM1 syncs and white fills. Callers add it where the
/// reference does. Asks `go_on` before each band; Ok(false) when it said
/// no and the write stopped part way.
async fn send_plane(
    epd: &mut Epd,
    ram_cmd: u8,
    fb: &Framebuffer,
    tx_band: &mut [u8; BAND_BYTES],
    go_on: &mut dyn FnMut() -> bool,
) -> Result<bool, PanelError> {
    epd.begin_ram_write(ram_cmd).await?;
    let mut y = 0;
    let mut result = Ok(true);
    while y < HEIGHT {
        if !go_on() {
            result = Ok(false);
            break;
        }
        let len = fill_transformed_band(fb, y, tx_band);
        if let Err(err) = epd.ram_chunk(&tx_band[..len]).await {
            result = Err(err);
            break;
        }
        y += BAND_ROWS;
    }
    epd.end_ram_write();
    Ok(result?)
}

/// Fill a RAM plane with a constant byte (0xFF = white), row by row.
///
/// Deliberately does NOT send DATA_STOP, for the same reason as `send_plane`
/// above: callers add it where the reference driver does.
async fn fill_plane(epd: &mut Epd, ram_cmd: u8, fill: u8) -> Result<(), PanelError> {
    let mut row = [0u8; ROW_BYTES];
    row.fill(fill);
    epd.begin_ram_write(ram_cmd).await?;
    let mut result = Ok(());
    for _ in 0..HEIGHT {
        if let Err(err) = epd.ram_chunk(&row).await {
            result = Err(err);
            break;
        }
    }
    epd.end_ram_write();
    Ok(result?)
}
