use super::{Epd, PanelError};
use display::epd::{
    fill_transformed_band, ram_x_counter, ram_x_range, ram_y_counter, ram_y_range,
    update_control_1, update_control_2, RefreshMode, SpiOp, CMD_DEEP_SLEEP,
    CMD_DISPLAY_UPDATE_CTRL1, CMD_DISPLAY_UPDATE_CTRL2, CMD_MASTER_ACTIVATION,
    CMD_SET_RAM_X_COUNTER, CMD_SET_RAM_X_RANGE, CMD_SET_RAM_Y_COUNTER, CMD_SET_RAM_Y_RANGE,
    CMD_WRITE_RAM_BW, CMD_WRITE_RAM_RED, CMD_WRITE_TEMPERATURE, FAST_CLEAN_TEMPERATURE,
    INIT_SEQUENCE, UPDATE_SEQUENCE_LOAD_TEMP, WAKE_INIT_SEQUENCE,
};
use display::epd::{
    quick_turn_frames, quick_turn_lut, CMD_GATE_VOLTAGE, CMD_SOURCE_VOLTAGE, CMD_WRITE_LUT,
    CMD_WRITE_VCOM, FAST_GATE_VOLTAGE, FAST_SOURCE_VOLTAGES, FAST_VCOM,
};
use display::fb::Framebuffer;
use display::{Rect, BAND_BYTES, BAND_ROWS, HEIGHT};
use embassy_time::Instant;

pub(crate) async fn init_panel(epd: &mut Epd) -> Result<(), PanelError> {
    run_init_sequence(epd, INIT_SEQUENCE).await
}

/// Faster wake re-init: skips `AUTO_WRITE_{BW,RED}_RAM` clears because the
/// first paint after wake unconditionally streams full BW and RED planes.
pub(crate) async fn init_panel_wake(epd: &mut Epd) -> Result<(), PanelError> {
    run_init_sequence(epd, WAKE_INIT_SEQUENCE).await
}

async fn run_init_sequence(epd: &mut Epd, sequence: &[SpiOp]) -> Result<(), PanelError> {
    for op in sequence {
        match *op {
            SpiOp::Reset => epd.reset().await,
            SpiOp::WaitBusy => epd.wait_ready().await?,
            SpiOp::Command { cmd, data } => {
                epd.command(cmd, data).await?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn flush(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    screen_on: bool,
    mode: RefreshMode,
    prev_staged: bool,
    quick_allowed: bool,
) -> Result<(), PanelError> {
    let bw_start = Instant::now();
    write_ram(epd, CMD_WRITE_RAM_BW, fb).await?;
    esp_println::println!(
        "display: write BW RAM {:?} {} ms",
        mode,
        bw_start.elapsed().as_millis()
    );
    refresh(
        epd,
        fb,
        prev_fb,
        screen_on,
        mode,
        prev_staged,
        quick_allowed,
    )
    .await
}

/// [`flush`] for a frame [`stage_frame`] already wrote to BW RAM, while
/// the reader was still on the page before: the refresh starts without
/// streaming the frame again. RED RAM is handled as [`flush`] handles it,
/// so every mode works: Full and FastClean write `fb` (the staged frame)
/// there too.
pub(crate) async fn flush_staged(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    screen_on: bool,
    mode: RefreshMode,
    prev_staged: bool,
    quick_allowed: bool,
) -> Result<(), PanelError> {
    esp_println::println!("display: BW RAM already holds the staged page");
    refresh(
        epd,
        fb,
        prev_fb,
        screen_on,
        mode,
        prev_staged,
        quick_allowed,
    )
    .await
}

/// Write `fb` to BW RAM ahead of the refresh that will show it, asking
/// `go_on` before each band. Ok(false) when it said no: BW RAM is then part
/// written, which nothing relies on, since every flush but
/// [`flush_staged`] writes BW in full. RED RAM, which holds the frame on
/// screen, is not touched, and neither is the panel image.
pub(crate) async fn stage_frame(
    epd: &mut Epd,
    fb: &Framebuffer,
    go_on: impl FnMut() -> bool,
) -> Result<bool, PanelError> {
    write_ram_while(epd, CMD_WRITE_RAM_BW, fb, go_on).await
}

/// The rest of a flush once BW RAM holds `fb`: RED RAM as the mode needs
/// it, then the waveform.
async fn refresh(
    epd: &mut Epd,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    screen_on: bool,
    mode: RefreshMode,
    prev_staged: bool,
    quick_allowed: bool,
) -> Result<(), PanelError> {
    if mode == RefreshMode::Fast {
        if prev_staged {
            // The previous frame was prestaged into RED RAM right after the
            // last refresh settled, so this page turn streams only BW.
            esp_println::println!("display: RED RAM already holds previous");
        } else {
            let red_start = Instant::now();
            write_ram(epd, CMD_WRITE_RAM_RED, prev_fb).await?;
            esp_println::println!(
                "display: write RED RAM previous {} ms",
                red_start.elapsed().as_millis()
            );
        }
    } else {
        let red_start = Instant::now();
        write_ram(epd, CMD_WRITE_RAM_RED, fb).await?;
        esp_println::println!(
            "display: write RED RAM current {} ms",
            red_start.elapsed().as_millis()
        );
    }

    esp_println::println!("display: refresh activate");
    if mode == RefreshMode::FastClean {
        epd.command(CMD_WRITE_TEMPERATURE, &FAST_CLEAN_TEMPERATURE)
            .await?;
    }
    // A page turn on a warm panel runs the panel's own waveform from a copy
    // with a shorter main phase, written over whatever LUT the last update
    // loaded. The update sequence then leaves out the OTP load (0x10). The
    // caller withholds it from turns into or out of a page with images,
    // whose dithered dots need the full drive to leave no residue.
    let quick_frames = if mode == RefreshMode::Fast && quick_allowed {
        quick_turn_frames(crate::panel_temp::celsius())
    } else {
        None
    };
    let mut sequence = update_control_2(mode, screen_on, false);
    if let Some(frames) = quick_frames {
        epd.command(CMD_WRITE_LUT, &quick_turn_lut(frames)).await?;
        epd.command(CMD_GATE_VOLTAGE, &[FAST_GATE_VOLTAGE]).await?;
        epd.command(CMD_SOURCE_VOLTAGE, &FAST_SOURCE_VOLTAGES)
            .await?;
        epd.command(CMD_WRITE_VCOM, &[FAST_VCOM]).await?;
        sequence &= !0x10;
    }
    epd.command(CMD_DISPLAY_UPDATE_CTRL1, &update_control_1(mode))
        .await?;
    epd.command(CMD_DISPLAY_UPDATE_CTRL2, &[sequence]).await?;
    epd.command(CMD_MASTER_ACTIVATION, &[]).await?;
    #[cfg(feature = "bench-serial")]
    crate::light_sleep::trace::activate();
    let start = Instant::now();
    epd.wait_ready().await?;
    let elapsed = start.elapsed();
    #[cfg(feature = "bench-serial")]
    crate::light_sleep::trace::refresh(elapsed.as_millis());
    esp_println::println!("display: refresh busy {} ms", elapsed.as_millis());
    esp_println::println!(
        "bench: refresh mode={:?} busy_ms={} screen_on={} quick_frames={} ctrl2={:#04x}",
        mode,
        elapsed.as_millis(),
        screen_on,
        quick_frames.unwrap_or(0),
        sequence,
    );
    if mode == RefreshMode::FastClean {
        // Re-load the real sensor temperature so the next Fast partial
        // picks its OTP waveform for the actual ambient temperature
        // instead of the 90 C override.
        epd.command(CMD_DISPLAY_UPDATE_CTRL2, &[UPDATE_SEQUENCE_LOAD_TEMP])
            .await?;
        epd.command(CMD_MASTER_ACTIVATION, &[]).await?;
        epd.wait_ready().await?;
    }
    Ok(())
}

/// Stage `fb` (the frame just shown) into RED RAM while the panel is idle,
/// so the next fast refresh can skip its previous-frame write entirely.
/// Runs off the page-turn critical path, right after a refresh settles.
pub(crate) async fn prestage_previous(epd: &mut Epd, fb: &Framebuffer) -> Result<(), PanelError> {
    write_ram(epd, CMD_WRITE_RAM_RED, fb).await
}

pub(crate) async fn sleep_panel(epd: &mut Epd) -> Result<(), PanelError> {
    let start = Instant::now();
    esp_println::println!("display: sleep start");
    esp_println::println!(
        "bench: sleep phase=power_down_start t_ms={}",
        start.as_millis()
    );
    epd.command(
        CMD_DISPLAY_UPDATE_CTRL2,
        &[update_control_2(RefreshMode::PowerDown, true, false)],
    )
    .await?;
    epd.command(CMD_MASTER_ACTIVATION, &[]).await?;
    epd.wait_ready().await?;
    esp_println::println!("display: sleep deep");
    esp_println::println!(
        "bench: sleep phase=power_down_done elapsed_ms={} t_ms={}",
        start.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
    Ok(epd.command(CMD_DEEP_SLEEP, &[0x01]).await?)
}

async fn write_ram(epd: &mut Epd, ram_command: u8, fb: &Framebuffer) -> Result<(), PanelError> {
    write_ram_while(epd, ram_command, fb, || true)
        .await
        .map(|_| ())
}

/// Stream `fb` into one RAM plane a band at a time, asking `go_on` before
/// each band. Ok(false) when it said no and the write stopped part way.
async fn write_ram_while(
    epd: &mut Epd,
    ram_command: u8,
    fb: &Framebuffer,
    mut go_on: impl FnMut() -> bool,
) -> Result<bool, PanelError> {
    let rect = Rect::FULL;
    epd.command(CMD_SET_RAM_X_RANGE, &ram_x_range(rect)).await?;
    epd.command(CMD_SET_RAM_Y_RANGE, &ram_y_range(rect)).await?;
    epd.command(CMD_SET_RAM_X_COUNTER, &ram_x_counter(rect))
        .await?;
    epd.command(CMD_SET_RAM_Y_COUNTER, &ram_y_counter(rect))
        .await?;

    epd.begin_ram_write(ram_command).await?;
    let mut y = 0;
    let mut result = Ok(true);
    while y < HEIGHT {
        if !go_on() {
            result = Ok(false);
            break;
        }
        // Transform directly into the SPI DMA TX buffer: one GDMA transfer per
        // band with no intermediate 8 KB staging buffer or copy.
        if let Err(err) = epd
            .ram_chunk_with(|buf| {
                let band: &mut [u8; BAND_BYTES] = (&mut buf[..BAND_BYTES])
                    .try_into()
                    .expect("DMA TX buffer fits one band");
                fill_transformed_band(fb, y, band)
            })
            .await
        {
            result = Err(err);
            break;
        }
        y += BAND_ROWS;
    }
    epd.end_ram_write();
    Ok(result?)
}
