use crate::display_flush::Epd;
use crate::upload::{upload_short_alias, UploadBegin, UploadChunk, UploadName};
use crate::{
    DISPLAY_COMMANDS, UPLOAD_BEGINS, UPLOAD_CHUNKS, UPLOAD_RESULTS, UPLOAD_RETURNS, UPLOAD_STOPPED,
    UPLOAD_STOP_REQUESTS,
};
use app_core::DisplayCommand;
use core::sync::atomic::{AtomicU8, Ordering};
use embassy_futures::select::{select, Either};
use embedded_hal::delay::DelayNs;
use embedded_hal::digital::OutputPin;
use embedded_hal::spi::{Operation, SpiBus as BlockingSpiBus, SpiDevice};
use embedded_sdmmc::sdcard::CardType;
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};
use embedded_sdmmc::{Directory, Mode, SdCard, TimeSource, Timestamp, VolumeIdx, VolumeManager};
use esp_hal::gpio::Output;
use esp_hal::spi::master::Config as SpiConfig;
use esp_hal::time::Rate;
use hal_ext::spi_dma::DirectSpiDmaBus;

/// SD SPI-mode identification must run at 100-400 kHz; data transfer is
/// specced to 25 MHz. The shared bus otherwise runs at the active panel's
/// clock, which on the X4 (SSD1677, 40 MHz) is out of SD spec entirely and
/// what the read-retry machinery in the EPUB path was quietly absorbing.
const SD_IDENT_FREQ_KHZ: u32 = 400;
const SD_DATA_FREQ_MHZ: u32 = 20;
/// Restore frequency after SD access: the active panel's SPI clock. This
/// MUST be per-panel — the UC8253 (X3) can't decode above ~20 MHz, so
/// restoring the X4's 40 MHz leaves the panel deaf to every subsequent
/// command (init included, since the boot catalog read precedes it).
const DISPLAY_FREQ_HZ: u32 = display::epd::SPI_HZ;

/// Block-level SD transaction counters for `bench:` telemetry. Single-writer
/// (all SD traffic runs on the storage/display task), so plain load+store is
/// enough on this RV32IMC core — no RMW atomics needed. Read via `snapshot`
/// deltas around a workload; never reset, so concurrent snapshots stay
/// comparable.
pub(crate) mod sd_stats {
    use core::sync::atomic::{AtomicU32, Ordering};

    pub(crate) static READ_CALLS: AtomicU32 = AtomicU32::new(0);
    pub(crate) static READ_BLOCKS: AtomicU32 = AtomicU32::new(0);
    pub(crate) static WRITE_CALLS: AtomicU32 = AtomicU32::new(0);
    pub(crate) static WRITE_BLOCKS: AtomicU32 = AtomicU32::new(0);
    /// Wall time inside block reads and writes (bench builds only).
    #[cfg(feature = "bench-serial")]
    pub(crate) static READ_MICROS: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) static WRITE_MICROS: AtomicU32 = AtomicU32::new(0);
    /// SPI transactions on the card (bench builds only), split at
    /// `SHORT_TXN_BYTES`: short ones carry command bytes and the R1, busy,
    /// data-token and CRC polls; the rest move data blocks and registers.
    /// Their wall time against READ_MICROS separates bus work from the
    /// driver's own CPU time.
    #[cfg(feature = "bench-serial")]
    pub(crate) static SPI_SHORT_TXNS: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) static SPI_SHORT_MICROS: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) static SPI_DATA_TXNS: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) static SPI_DATA_BYTES: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) static SPI_DATA_MICROS: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) const SHORT_TXN_BYTES: usize = 8;
    /// Block reads and writes that returned an error (bench builds only).
    #[cfg(feature = "bench-serial")]
    pub(crate) static READ_ERRORS: AtomicU32 = AtomicU32::new(0);
    #[cfg(feature = "bench-serial")]
    pub(crate) static WRITE_ERRORS: AtomicU32 = AtomicU32::new(0);

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct Snapshot {
        pub(crate) read_calls: u32,
        pub(crate) read_blocks: u32,
        pub(crate) write_calls: u32,
        pub(crate) write_blocks: u32,
    }

    pub(crate) fn snapshot() -> Snapshot {
        Snapshot {
            read_calls: READ_CALLS.load(Ordering::Relaxed),
            read_blocks: READ_BLOCKS.load(Ordering::Relaxed),
            write_calls: WRITE_CALLS.load(Ordering::Relaxed),
            write_blocks: WRITE_BLOCKS.load(Ordering::Relaxed),
        }
    }

    impl Snapshot {
        pub(crate) fn since(self, start: Snapshot) -> Snapshot {
            Snapshot {
                read_calls: self.read_calls.wrapping_sub(start.read_calls),
                read_blocks: self.read_blocks.wrapping_sub(start.read_blocks),
                write_calls: self.write_calls.wrapping_sub(start.write_calls),
                write_blocks: self.write_blocks.wrapping_sub(start.write_blocks),
            }
        }
    }

    /// Reads and clears a counter (bench builds only; no atomic swap on
    /// this core, so a concurrent bump can be lost).
    #[cfg(feature = "bench-serial")]
    pub(crate) fn take(counter: &AtomicU32) -> u32 {
        let value = counter.load(Ordering::Relaxed);
        counter.store(0, Ordering::Relaxed);
        value
    }

    pub(crate) fn bump(counter: &AtomicU32, amount: u32) {
        let value = counter.load(Ordering::Relaxed).wrapping_add(amount);
        counter.store(value, Ordering::Relaxed);
    }
}

/// The FAT layer hands a run of whole sectors within a cluster to one read
/// or write call, which the X4 sends as a single multi-block command (CMD18
/// or CMD25). No X3 has run either yet, so the X3 still moves such a run one
/// CMD17 or CMD24 per sector, exactly as it did before batching.
const SINGLE_BLOCK_IO: bool = cfg!(feature = "device-x3");

/// Counts physical block transactions on their way to the SD card, so bench
/// telemetry can report exact CMD17/CMD18/CMD24-level traffic per workload.
pub(crate) struct CountingDevice<B>(B);

impl<B: BlockDevice> BlockDevice for CountingDevice<B> {
    type Error = B::Error;

    fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        let commands = if SINGLE_BLOCK_IO { blocks.len() } else { 1 };
        sd_stats::bump(&sd_stats::READ_CALLS, commands as u32);
        sd_stats::bump(&sd_stats::READ_BLOCKS, blocks.len() as u32);
        #[cfg(feature = "bench-serial")]
        let started = embassy_time::Instant::now();
        let result = if SINGLE_BLOCK_IO {
            blocks
                .iter_mut()
                .zip(start_block_idx.0..)
                .try_for_each(|(block, idx)| {
                    self.0.read(core::slice::from_mut(block), BlockIdx(idx))
                })
        } else {
            self.0.read(blocks, start_block_idx)
        };
        #[cfg(feature = "bench-serial")]
        {
            sd_stats::bump(&sd_stats::READ_MICROS, started.elapsed().as_micros() as u32);
            if let Err(err) = &result {
                sd_stats::bump(&sd_stats::READ_ERRORS, 1);
                esp_println::println!(
                    "bench: sd_error op=read block={} blocks={} err={:?}",
                    start_block_idx.0,
                    blocks.len(),
                    err
                );
            }
        }
        result
    }

    fn write(&self, blocks: &[Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        let commands = if SINGLE_BLOCK_IO { blocks.len() } else { 1 };
        sd_stats::bump(&sd_stats::WRITE_CALLS, commands as u32);
        sd_stats::bump(&sd_stats::WRITE_BLOCKS, blocks.len() as u32);
        #[cfg(feature = "bench-serial")]
        let started = embassy_time::Instant::now();
        let result = if SINGLE_BLOCK_IO {
            blocks
                .iter()
                .zip(start_block_idx.0..)
                .try_for_each(|(block, idx)| {
                    self.0.write(core::slice::from_ref(block), BlockIdx(idx))
                })
        } else {
            self.0.write(blocks, start_block_idx)
        };
        #[cfg(feature = "bench-serial")]
        {
            sd_stats::bump(
                &sd_stats::WRITE_MICROS,
                started.elapsed().as_micros() as u32,
            );
            if let Err(err) = &result {
                sd_stats::bump(&sd_stats::WRITE_ERRORS, 1);
                esp_println::println!(
                    "bench: sd_error op=write block={} blocks={} err={:?}",
                    start_block_idx.0,
                    blocks.len(),
                    err
                );
            }
        }
        result
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.0.num_blocks()
    }
}

pub(crate) struct StaticTime;

impl TimeSource for StaticTime {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 56,
            zero_indexed_month: 4,
            zero_indexed_day: 19,
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SdDelay;

impl DelayNs for SdDelay {
    fn delay_ns(&mut self, ns: u32) {
        sd_spi_pace(ns.saturating_div(100).max(1));
    }
}

pub(crate) struct SdSpiDevice<'a, SPI, CS> {
    pub(crate) spi: &'a mut SPI,
    pub(crate) cs: &'a mut CS,
    pub(crate) delay: SdDelay,
}

/// Also sizes the shared bus's RX DMA buffer in main.rs: SD traffic is the
/// only read path on SPI2 (the EPD is write-only), and the bus moves every
/// SD transfer through its DMA buffers in pieces this size. Writes also
/// bounce through one of these chunks on the way.
/// X4 transfers a full sector per DMA operation. X3 retains the smaller
/// buffer because its static stack region is close to the link-time floor.
pub(crate) const SD_SPI_CHUNK_BYTES: usize = if cfg!(feature = "device-x3") { 64 } else { 512 };

#[repr(align(4))]
struct AlignedSdChunk([u8; SD_SPI_CHUNK_BYTES]);

fn sd_spi_pace(iterations: u32) {
    for _ in 0..iterations {
        core::hint::spin_loop();
    }
}

impl<SPI, CS> embedded_hal::spi::ErrorType for SdSpiDevice<'_, SPI, CS>
where
    SPI: embedded_hal::spi::ErrorType,
{
    type Error = SPI::Error;
}

impl<SPI, CS> SpiDevice for SdSpiDevice<'_, SPI, CS>
where
    SPI: BlockingSpiBus<u8>,
    CS: OutputPin,
{
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        #[cfg(feature = "bench-serial")]
        let started = embassy_time::Instant::now();
        let _ = self.cs.set_low();
        let mut result = Ok(());

        for operation in operations.iter_mut() {
            result = match operation {
                Operation::Read(buffer) => self.read_with_sd_clocks(buffer),
                Operation::Write(buffer) => self.write_chunked(buffer),
                Operation::Transfer(read, write) => self.transfer_chunked(read, write),
                Operation::TransferInPlace(buffer) => self.transfer_in_place_chunked(buffer),
                Operation::DelayNs(ns) => {
                    self.delay.delay_ns(*ns);
                    Ok(())
                }
            };

            if result.is_err() {
                break;
            }
        }

        let _ = self.spi.flush();
        let _ = self.cs.set_high();
        #[cfg(feature = "bench-serial")]
        {
            let micros = started.elapsed().as_micros() as u32;
            let bytes: usize = operations
                .iter()
                .map(|operation| match operation {
                    Operation::Read(buffer) => buffer.len(),
                    Operation::Write(buffer) => buffer.len(),
                    Operation::Transfer(read, write) => read.len().max(write.len()),
                    Operation::TransferInPlace(buffer) => buffer.len(),
                    Operation::DelayNs(_) => 0,
                })
                .sum();
            if bytes <= sd_stats::SHORT_TXN_BYTES {
                sd_stats::bump(&sd_stats::SPI_SHORT_TXNS, 1);
                sd_stats::bump(&sd_stats::SPI_SHORT_MICROS, micros);
            } else {
                sd_stats::bump(&sd_stats::SPI_DATA_TXNS, 1);
                sd_stats::bump(&sd_stats::SPI_DATA_BYTES, bytes as u32);
                sd_stats::bump(&sd_stats::SPI_DATA_MICROS, micros);
            }
        }
        result
    }
}

impl<SPI, CS> SdSpiDevice<'_, SPI, CS>
where
    SPI: BlockingSpiBus<u8>,
{
    // Every operation goes out as a full-duplex transfer_in_place, which the
    // DMA bus copies through its own buffers in SD_SPI_CHUNK_BYTES pieces.
    // Clocking straight from the caller's buffer spares each one-byte poll
    // a block-sized fill, and each data block two copies.

    fn read_with_sd_clocks(&mut self, buffer: &mut [u8]) -> Result<(), SPI::Error> {
        buffer.fill(0xFF);
        self.spi.transfer_in_place(buffer)
    }

    fn write_chunked(&mut self, buffer: &[u8]) -> Result<(), SPI::Error> {
        for chunk in buffer.chunks(SD_SPI_CHUNK_BYTES) {
            let mut bounce = AlignedSdChunk([0xFF; SD_SPI_CHUNK_BYTES]);
            let bounce = &mut bounce.0[..chunk.len()];
            bounce.copy_from_slice(chunk);
            self.spi.transfer_in_place(bounce)?;
        }
        Ok(())
    }

    fn transfer_chunked(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), SPI::Error> {
        let common = read.len().min(write.len());
        let (read_common, read_tail) = read.split_at_mut(common);
        let (write_common, write_tail) = write.split_at(common);

        read_common.copy_from_slice(write_common);
        self.spi.transfer_in_place(read_common)?;
        if !read_tail.is_empty() {
            self.read_with_sd_clocks(read_tail)?;
        }
        if !write_tail.is_empty() {
            self.write_chunked(write_tail)?;
        }
        Ok(())
    }

    fn transfer_in_place_chunked(&mut self, buffer: &mut [u8]) -> Result<(), SPI::Error> {
        self.spi.transfer_in_place(buffer)
    }
}

type SdSpi<'a> = SdSpiDevice<'a, DirectSpiDmaBus<'static>, Output<'static>>;

type SdCardDevice<'a> = CountingDevice<SdCard<SdSpi<'a>, SdDelay>>;
pub(crate) type SdRoot<'a> = Directory<'a, SdCardDevice<'a>, StaticTime, 8, 8, 1>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SdSessionError {
    CardInit,
    Volume,
    Root,
}

/// Each per-page-turn SD access shares the SPI bus with the panel, so the
/// card is re-acquired every call. A *cold* acquire runs the SD SPI init
/// handshake (CMD0/ACMD41), specced to take up to hundreds of milliseconds
/// — far more than the section read itself. While the device stays awake
/// the card never loses power or its SPI-mode init, so after the first
/// successful acquire we remember its `CardType` and skip the handshake on
/// later sessions via `mark_card_as_init`. Deep sleep resets the chip and
/// clears this static, forcing one honest cold acquire on wake. A warm
/// acquire that can't open the volume falls back to a cold one, so a wrong
/// guess is at worst as slow as before — never a failed read.
const WARM_CARD_NONE: u8 = 0;
static WARM_CARD_CODE: AtomicU8 = AtomicU8::new(WARM_CARD_NONE);

fn remembered_card_type() -> Option<CardType> {
    match WARM_CARD_CODE.load(Ordering::Relaxed) {
        1 => Some(CardType::SD1),
        2 => Some(CardType::SD2),
        3 => Some(CardType::SDHC),
        _ => None,
    }
}

fn remember_card_type(card_type: CardType) {
    let code = match card_type {
        CardType::SD1 => 1,
        CardType::SD2 => 2,
        CardType::SDHC => 3,
    };
    WARM_CARD_CODE.store(code, Ordering::Relaxed);
}

fn forget_card_warmth() {
    WARM_CARD_CODE.store(WARM_CARD_NONE, Ordering::Relaxed);
}

/// Kept out of line: the VolumeManager/SdCard session state is multi-KB
/// and must not be pooled into every caller's frame.
#[inline(never)]
pub(crate) fn with_root<R>(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    f: impl for<'a> FnOnce(&SdRoot<'a>) -> R,
) -> Result<R, SdSessionError> {
    epd.deselect_display();
    sd_cs.set_high();
    esp_println::println!("sd: session enter");

    // The callback is consumed only once the root dir is open, so a warm
    // acquire that bails before then leaves it intact for the cold retry.
    let mut pending = Some(f);
    let mut result = Err(SdSessionError::CardInit);
    if let Some(card_type) = remembered_card_type() {
        result = run_sd_session(epd, sd_cs, Some(card_type), &mut pending);
        if result.is_err() {
            esp_println::println!("sd: warm reuse failed, cold retry");
            forget_card_warmth();
        }
    }
    if pending.is_some() {
        result = run_sd_session(epd, sd_cs, None, &mut pending);
    }

    esp_println::println!("sd: session exit");
    sd_cs.set_high();
    clock_sd_idle(epd);
    let _ = epd
        .spi_mut()
        .apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(DISPLAY_FREQ_HZ)));
    result
}

/// Clock two dummy `0xFF` bytes (16 cycles, above the SD SPI spec minimum of 8)
/// with both chip selects high so the microSD card releases MISO and enters
/// its low-power idle state. Must run while the bus is still at an in-spec SD
/// clock rather than the panel's 40 MHz display rate.
fn clock_sd_idle(epd: &mut Epd) {
    let spi = epd.spi_mut();
    let mut idle = [0xFFu8; 2];
    let _ = BlockingSpiBus::transfer_in_place(spi, &mut idle);
    let _ = BlockingSpiBus::flush(spi);
}

/// One SD acquire + open-root + callback. `assume_init` skips the init
/// handshake for a card known to still be warm. The callback is taken from
/// `f` only after the root dir opens, so any earlier failure returns with
/// `f` untouched for the caller to retry cold.
#[allow(unsafe_code)]
#[inline(never)]
fn run_sd_session<R, F>(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    assume_init: Option<CardType>,
    f: &mut Option<F>,
) -> Result<R, SdSessionError>
where
    F: for<'a> FnOnce(&SdRoot<'a>) -> R,
{
    // Identification phase: 400 kHz with at least 74 wake clocks while no
    // chip select is asserted, per the SD spec and embedded-sdmmc's docs.
    // Harmless for an already-initialised card (it ignores the bus while
    // deselected), so the warm path runs it too rather than special-casing.
    {
        let spi = epd.spi_mut();
        let _ = spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_khz(SD_IDENT_FREQ_KHZ)));
        let mut wake = [0xFFu8; 10];
        let _ = BlockingSpiBus::transfer_in_place(spi, &mut wake);
        let _ = BlockingSpiBus::flush(spi);
    }

    let spi = SdSpiDevice {
        spi: epd.spi_mut(),
        cs: sd_cs,
        delay: SdDelay,
    };
    let card = SdCard::new(spi, SdDelay);
    match assume_init {
        Some(card_type) => {
            // SAFETY: the card has stayed powered and in SPI mode since the
            // cold acquire that recorded this type; reads below skip
            // re-init because the type is already set. A stale guess
            // surfaces as an open_volume failure and a cold retry, so this
            // never reads with the wrong addressing mode silently.
            unsafe { card.mark_card_as_init(card_type) };
        }
        None => {
            esp_println::println!("sd: card probe");
            if card.num_bytes().is_err() {
                return Err(SdSessionError::CardInit);
            }
            esp_println::println!("sd: card ready");
            if let Some(card_type) = card.get_card_type() {
                remember_card_type(card_type);
            }
        }
    }

    // Card acquired: switch to the in-spec data rate for the rest of the
    // session.
    card.spi(|device| {
        let _ = device
            .spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_mhz(SD_DATA_FREQ_MHZ)));
    });
    let volume_mgr: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(CountingDevice(card), StaticTime, 5000);
    // Bind the outcome so the open_volume scrutinee temporary (which borrows
    // volume_mgr) is dropped at the `;` while volume_mgr is still alive,
    // rather than racing volume_mgr's own drop at the function tail.
    let result = match volume_mgr.open_volume(VolumeIdx(0)) {
        Ok(volume) => {
            esp_println::println!("sd: volume open");
            let raw_volume = volume.to_raw_volume();
            if let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) {
                esp_println::println!("sd: root open");
                let root = Directory::new(raw_root, &volume_mgr);
                let callback = f.take().expect("sd session callback present");
                let value = callback(&root);
                esp_println::println!("sd: root callback done");
                drop(root);
                let _ = volume_mgr.close_volume(raw_volume);
                Ok(value)
            } else {
                let _ = volume_mgr.close_volume(raw_volume);
                Err(SdSessionError::Root)
            }
        }
        Err(_) => Err(SdSessionError::Volume),
    };
    result
}

/// The upload phase: one SD session held open for the rest of the sync
/// session, writing browser-sent books to /BOOKS as they stream in.
/// Returns only after every open FAT handle has been dropped and display-speed
/// SPI has been restored. Sleep is re-queued for the normal display shutdown
/// path; wireless Exit receives an explicit stopped acknowledgement.
pub(crate) async fn upload_session(epd: &mut Epd, sd_cs: &mut Output<'static>) {
    crate::upload::UPLOAD_SESSION_ACTIVE.store(true, portable_atomic::Ordering::SeqCst);
    epd.deselect_display();
    sd_cs.set_high();
    esp_println::println!("upload: session enter");

    {
        let spi = epd.spi_mut();
        let _ = spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_khz(SD_IDENT_FREQ_KHZ)));
        let mut wake = [0xFFu8; 10];
        let _ = BlockingSpiBus::transfer_in_place(spi, &mut wake);
        let _ = BlockingSpiBus::flush(spi);
    }

    let spi = SdSpiDevice {
        spi: epd.spi_mut(),
        cs: sd_cs,
        delay: SdDelay,
    };
    let card = SdCard::new(spi, SdDelay);
    if card.num_bytes().is_err() {
        esp_println::println!("upload: card init failed");
        let exit = refuse_uploads_until_exit().await;
        finish_upload_session(epd, sd_cs, exit).await;
        return;
    }
    card.spi(|device| {
        let _ = device
            .spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_mhz(SD_DATA_FREQ_MHZ)));
    });
    // `upload_session` is an async fn held inside `display_task`'s static
    // future, so size its handle tables tightly: peak usage is 4 dirs
    // (`root`, `BOOKS`, `XTEINK`, `LABELS`) and 1 open file at a time.
    let volume_mgr: VolumeManager<_, _, 4, 2, 1> =
        VolumeManager::new_with_limits(CountingDevice(card), StaticTime, 5000);
    let Ok(volume) = volume_mgr.open_volume(VolumeIdx(0)) else {
        esp_println::println!("upload: volume open failed");
        let exit = refuse_uploads_until_exit().await;
        drop(volume_mgr);
        finish_upload_session(epd, sd_cs, exit).await;
        return;
    };
    let raw_volume = volume.to_raw_volume();
    let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) else {
        esp_println::println!("upload: root open failed");
        let exit = refuse_uploads_until_exit().await;
        let _ = volume_mgr.close_volume(raw_volume);
        drop(volume_mgr);
        finish_upload_session(epd, sd_cs, exit).await;
        return;
    };
    let root = Directory::new(raw_root, &volume_mgr);
    // New books invalidate the catalog snapshot: the next boot's cache
    // load misses and runs a full scan, which is how uploads surface.
    if let Ok(xteink) = root.open_dir("XTEINK") {
        let _ = remove_file_reclaiming_clusters(&xteink, "CATALOG.BIN");
        esp_println::println!("upload: catalog snapshot invalidated");
    }
    let exit = match open_books_dir(&root) {
        Some(books) => serve_uploads(&root, &books).await,
        None => {
            // No /BOOKS and none can be made: nothing on the card to
            // protect. Refuse uploads but still honour Exit and Sleep.
            esp_println::println!("upload: BOOKS directory unavailable");
            refuse_uploads_until_exit().await
        }
    };
    drop(root);
    let _ = volume_mgr.close_volume(raw_volume);
    drop(volume_mgr);
    finish_upload_session(epd, sd_cs, exit).await;
}

fn open_books_dir<
    'a,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'a Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match root.open_dir("BOOKS") {
        Ok(books) => Some(books),
        Err(_) => match root.make_dir_in_dir("BOOKS") {
            Ok(()) => root.open_dir("BOOKS").ok(),
            Err(_) => None,
        },
    }
}

/// Serve upload and removal requests until the session's Exit or a Sleep.
async fn serve_uploads<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    books: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> UploadSessionExit
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    loop {
        let begin = match select(
            UPLOAD_BEGINS.receive(),
            select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
        )
        .await
        {
            Either::First(begin) => begin,
            Either::Second(Either::First(())) => return UploadSessionExit::Wireless,
            Either::Second(Either::Second(DisplayCommand::Sleep)) => {
                return UploadSessionExit::Sleep
            }
            Either::Second(Either::Second(
                DisplayCommand::Render(_) | DisplayCommand::StageNext { .. },
            )) => continue,
        };
        let ok = if begin.delete {
            let removed = if begin.in_books {
                remove_file_reclaiming_clusters(books, begin.name.as_str())
            } else {
                remove_file_reclaiming_clusters(root, begin.name.as_str())
            };
            if removed {
                crate::reader_cache_files::delete_upload_label(root, begin.name.as_str());
            }
            removed
        } else {
            match write_one_book(books, &begin).await {
                UploadWrite::Finished(Some(written_name)) => {
                    // New uploads carry their display name in VFAT itself.
                    // Remove a stale sidecar sharing the chosen alias.
                    crate::reader_cache_files::delete_upload_label(root, written_name.as_str());
                    true
                }
                UploadWrite::Finished(None) => false,
                UploadWrite::Interrupted(exit) => return exit,
            }
        };
        esp_println::println!(
            "upload: '{}' {} ok={}",
            begin.name,
            if begin.delete { "delete" } else { "write" },
            ok
        );
        UPLOAD_RESULTS.send(ok).await;
    }
}

async fn finish_upload_session(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    exit: UploadSessionExit,
) {
    sd_cs.set_high();
    clock_sd_idle(epd);
    let _ = epd
        .spi_mut()
        .apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(DISPLAY_FREQ_HZ)));
    crate::upload::UPLOAD_SESSION_ACTIVE.store(false, portable_atomic::Ordering::SeqCst);
    match exit {
        UploadSessionExit::Sleep => DISPLAY_COMMANDS.send(DisplayCommand::Sleep).await,
        UploadSessionExit::Wireless => UPLOAD_STOPPED.send(()).await,
    }
}

#[derive(Clone, Copy)]
enum UploadSessionExit {
    Sleep,
    Wireless,
}

enum UploadWrite {
    Finished(Option<UploadName>),
    Interrupted(UploadSessionExit),
}

/// Remove a file without leaking its FAT cluster chain.
///
/// The pinned embedded-sdmmc delete operation only marks the directory entries
/// deleted; it does not release the file's clusters. Truncating through the
/// public API first releases that chain, after which deleting removes the long
/// and short name records. Keep the file handle in its own scope so deletion
/// cannot fail with `FileAlreadyOpen` and leave the zero-length entry behind.
pub(crate) fn remove_file_reclaiming_clusters<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    directory: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    {
        let Ok(file) = directory.open_file_in_dir(name, Mode::ReadWriteTruncate) else {
            return false;
        };
        drop(file);
    }
    directory.delete_file_in_dir(name).is_ok()
}

async fn write_one_book<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    books: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    begin: &UploadBegin,
) -> UploadWrite
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(target) = resolve_upload_target(books, begin) else {
        return match drain_until_end().await {
            Ok(()) => UploadWrite::Finished(None),
            Err(exit) => UploadWrite::Interrupted(exit),
        };
    };
    let file = books.create_file_in_dir_lfn(begin.long_name.as_str(), target.name.as_str());
    let Ok(file) = file else {
        return match drain_until_end().await {
            Ok(()) => UploadWrite::Finished(None),
            Err(exit) => UploadWrite::Interrupted(exit),
        };
    };
    let mut failed = false;
    let mut aborted = false;
    loop {
        let chunk = match next_upload_chunk().await {
            Ok(chunk) => chunk,
            Err(exit) => {
                drop(file);
                let _ = remove_file_reclaiming_clusters(books, target.name.as_str());
                return UploadWrite::Interrupted(exit);
            }
        };
        if !failed && !chunk.abort {
            if let Some(buffer) = &chunk.buffer {
                if file.write(&buffer[..chunk.len.min(buffer.len())]).is_err() {
                    failed = true;
                }
            }
        }
        let last = chunk.last;
        aborted |= chunk.abort;
        recycle(chunk).await;
        if last || aborted {
            break;
        }
    }
    drop(file);
    if failed || aborted {
        let _ = remove_file_reclaiming_clusters(books, target.name.as_str());
        return UploadWrite::Finished(None);
    }
    UploadWrite::Finished(Some(target.name))
}

struct UploadTarget {
    name: UploadName,
}

/// Find an existing file with the same VFAT name or a free deterministic 8.3
/// alias for a new entry. Directory iteration completes before any create/open
/// call because embedded-sdmmc holds its internal borrow during callbacks.
fn resolve_upload_target<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    books: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    begin: &UploadBegin,
) -> Option<UploadTarget>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;

    if begin.long_name.is_empty() {
        return None;
    }
    for probe in 0..=u16::MAX {
        let candidate = if probe == 0 {
            begin.name.clone()
        } else {
            upload_short_alias(begin.long_name.as_str(), probe)
        };
        let candidate_sfn =
            embedded_sdmmc::ShortFileName::create_from_str(candidate.as_str()).ok()?;
        let mut exact_name = UploadName::new();
        let mut candidate_taken = false;
        let mut lfn_storage = [0u8; 192];
        let mut lfn_buffer = embedded_sdmmc::LfnBuffer::new(&mut lfn_storage);
        books
            .iterate_dir_lfn(&mut lfn_buffer, |entry, long_name| {
                if entry.attributes.is_directory() || entry.attributes.is_volume() {
                    return;
                }
                candidate_taken |= entry.name == candidate_sfn;
                if long_name.is_some_and(|name| name.eq_ignore_ascii_case(begin.long_name.as_str()))
                {
                    exact_name.clear();
                    let _ = write!(exact_name, "{}", entry.name);
                }
            })
            .ok()?;
        if !exact_name.is_empty() {
            // Safe first phase of replacement: never truncate the current
            // book. The browser gets a failed upload and the original plus
            // all cache artifacts remain untouched.
            return None;
        }
        if !candidate_taken {
            return Some(UploadTarget { name: candidate });
        }
    }
    None
}

/// Consumes one file's worth of chunks without a file to write into.
async fn drain_until_end() -> Result<(), UploadSessionExit> {
    loop {
        let chunk = next_upload_chunk().await?;
        let done = chunk.last || chunk.abort;
        recycle(chunk).await;
        if done {
            return Ok(());
        }
    }
}

async fn next_upload_chunk() -> Result<UploadChunk, UploadSessionExit> {
    loop {
        match select(
            UPLOAD_CHUNKS.receive(),
            select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
        )
        .await
        {
            Either::First(chunk) => return Ok(chunk),
            Either::Second(Either::First(())) => return Err(UploadSessionExit::Wireless),
            Either::Second(Either::Second(DisplayCommand::Sleep)) => {
                return Err(UploadSessionExit::Sleep)
            }
            Either::Second(Either::Second(
                DisplayCommand::Render(_) | DisplayCommand::StageNext { .. },
            )) => {}
        }
    }
}

async fn recycle(chunk: UploadChunk) {
    if let Some(buffer) = chunk.buffer {
        UPLOAD_RETURNS.send(buffer).await;
    }
}

/// Setup failed: answer every upload or removal with failure until the
/// session's Exit or a Sleep. Removals send no chunks, so they are answered
/// at once; waiting for chunks there deadlocked the web server.
async fn refuse_uploads_until_exit() -> UploadSessionExit {
    loop {
        match select(
            UPLOAD_BEGINS.receive(),
            select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
        )
        .await
        {
            Either::First(begin) if begin.delete => UPLOAD_RESULTS.send(false).await,
            Either::First(_) => match drain_until_end().await {
                Ok(()) => UPLOAD_RESULTS.send(false).await,
                Err(exit) => return exit,
            },
            Either::Second(Either::First(())) => return UploadSessionExit::Wireless,
            Either::Second(Either::Second(DisplayCommand::Sleep)) => {
                return UploadSessionExit::Sleep
            }
            Either::Second(Either::Second(
                DisplayCommand::Render(_) | DisplayCommand::StageNext { .. },
            )) => {}
        }
    }
}
