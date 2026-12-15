use embassy_time::{Duration, Instant, Timer};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal::spi as blocking_spi;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiBus;
use esp_hal::dma::{DmaRxBuf, DmaTxBuf};
use esp_hal::spi::master::{Config as SpiConfig, ConfigError, SpiDmaBus, SpiDmaTransfer};
use esp_hal::Async;

/// Restores `SpiDmaBus` if an in-place DMA write future is cancelled while a
/// transfer is still in flight.
struct RestoreGuard<'a, 'd> {
    slot: &'a mut Option<SpiDmaBus<'d, Async>>,
    rx: Option<DmaRxBuf>,
    transfer: Option<SpiDmaTransfer<'d, Async, DmaTxBuf>>,
}

impl Drop for RestoreGuard<'_, '_> {
    fn drop(&mut self) {
        if let (Some(rx), Some(mut transfer)) = (self.rx.take(), self.transfer.take()) {
            transfer.cancel();
            let (spi, tx) = transfer.wait();
            *self.slot = Some(spi.with_buffers(rx, tx));
        }
    }
}

/// Async SPI DMA bus that allows filling its DMA TX buffer in place before
/// starting a transfer, avoiding a second band-sized staging buffer and copy
/// while still implementing both blocking and async `SpiBus` traits.
pub struct DirectSpiDmaBus<'d> {
    bus: Option<SpiDmaBus<'d, Async>>,
}

impl<'d> DirectSpiDmaBus<'d> {
    pub fn new(bus: SpiDmaBus<'d, Async>) -> Self {
        Self { bus: Some(bus) }
    }

    fn bus_mut(&mut self) -> &mut SpiDmaBus<'d, Async> {
        self.bus
            .as_mut()
            .expect("SPI DMA bus restored after transfer")
    }

    pub fn apply_config(&mut self, config: &SpiConfig) -> Result<(), ConfigError> {
        self.bus_mut().apply_config(config)
    }

    /// Fill the TX DMA buffer directly via `fill` and stream the returned byte
    /// count onto the SPI bus without an intermediate copy.
    pub async fn write_in_place(
        &mut self,
        fill: impl FnOnce(&mut [u8]) -> usize,
    ) -> Result<(), esp_hal::spi::Error> {
        let bus = self
            .bus
            .take()
            .expect("SPI DMA bus restored after transfer");
        let (spi, rx, mut tx) = bus.split();
        let len = fill(tx.as_mut_slice());
        if len == 0 {
            self.bus = Some(spi.with_buffers(rx, tx));
            return Ok(());
        }
        assert!(
            len <= tx.capacity(),
            "in-place SPI write length exceeds DMA TX buffer capacity"
        );
        match spi.write(len, tx) {
            Ok(transfer) => {
                let mut guard = RestoreGuard {
                    slot: &mut self.bus,
                    rx: Some(rx),
                    transfer: Some(transfer),
                };
                if let Some(active) = guard.transfer.as_mut() {
                    active.wait_for_done().await;
                }
                if let (Some(rx), Some(transfer)) = (guard.rx.take(), guard.transfer.take()) {
                    let (spi, tx) = transfer.wait();
                    *guard.slot = Some(spi.with_buffers(rx, tx));
                }
                Ok(())
            }
            Err((err, spi, tx)) => {
                self.bus = Some(spi.with_buffers(rx, tx));
                Err(err)
            }
        }
    }
}

impl blocking_spi::ErrorType for DirectSpiDmaBus<'_> {
    type Error = esp_hal::spi::Error;
}

impl blocking_spi::SpiBus for DirectSpiDmaBus<'_> {
    fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.bus_mut().read(words)
    }

    fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.bus_mut().write(words)
    }

    fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        self.bus_mut().transfer(read, write)
    }

    fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.bus_mut().transfer_in_place(words)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        blocking_spi::SpiBus::flush(self.bus_mut())
    }
}

impl SpiBus for DirectSpiDmaBus<'_> {
    async fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.bus_mut().read_async(words).await
    }

    async fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.bus_mut().write_async(words).await
    }

    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        self.bus_mut().transfer_async(read, write).await
    }

    async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.bus_mut().transfer_in_place_async(words).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusyError {
    TimedOut,
}

pub struct EpdBus<SPI, CS, DC, BUSY, RST> {
    spi: SPI,
    cs: CS,
    dc: DC,
    busy: BUSY,
    rst: RST,
}

impl<SPI, CS, DC, BUSY, RST> EpdBus<SPI, CS, DC, BUSY, RST>
where
    SPI: SpiBus,
    CS: OutputPin,
    DC: OutputPin,
    BUSY: InputPin + Wait,
    RST: OutputPin,
{
    pub fn new(spi: SPI, cs: CS, dc: DC, busy: BUSY, rst: RST) -> Self {
        Self {
            spi,
            cs,
            dc,
            busy,
            rst,
        }
    }

    pub async fn reset(&mut self) {
        let _ = self.rst.set_high();
        Timer::after_millis(20).await;
        let _ = self.rst.set_low();
        Timer::after_millis(2).await;
        let _ = self.rst.set_high();
        Timer::after_millis(20).await;
    }

    pub async fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), SPI::Error> {
        self.select_command();
        let command_result = self.spi.write(&[cmd]).await;
        if command_result.is_err() {
            self.deselect();
            return command_result;
        }

        if !data.is_empty() {
            let _ = self.dc.set_high();
            let data_result = self.spi.write(data).await;
            self.deselect();
            data_result
        } else {
            self.deselect();
            Ok(())
        }
    }

    pub async fn begin_ram_write(&mut self, cmd: u8) -> Result<(), SPI::Error> {
        self.select_command();
        let result = self.spi.write(&[cmd]).await;
        if result.is_ok() {
            let _ = self.dc.set_high();
        } else {
            self.deselect();
        }
        result
    }

    pub async fn ram_chunk(&mut self, data: &[u8]) -> Result<(), SPI::Error> {
        self.spi.write(data).await
    }

    pub fn end_ram_write(&mut self) {
        self.deselect();
    }

    pub async fn wait_ready(&mut self) -> Result<(), BusyError> {
        // Give BUSY time to assert after a command before the level wait;
        // a too-early check would sail straight through a refresh.
        Timer::after_millis(1).await;
        // BUSY is active high. The interrupt-driven level wait returns
        // immediately if the pin is already low, replacing the 20 ms poll
        // loop's wake-ups and exit jitter; the ceiling matches the poll
        // loop's previous ~15 s give-up.
        embassy_time::with_timeout(Duration::from_secs(15), self.busy.wait_for_low())
            .await
            .map_err(|_| BusyError::TimedOut)?
            .map_err(|_| BusyError::TimedOut)
    }

    /// Two-phase BUSY wait for the UC8253 (Xteink X3): BUSY drops LOW while
    /// the controller works and returns HIGH when done, the opposite sense
    /// and shape of the SSD1677's active-high line. Wait for the falling
    /// edge first (bounded to 1 s — a refresh so quick it never shows LOW
    /// has already finished, so proceed), then for the return to HIGH.
    /// Mirrors CrossPoint's `BusyPolarity::X3TwoPhase` poll.
    ///
    /// Returns `(saw_low, elapsed_ms)` so callers can log whether the
    /// controller actually went busy. Never seeing LOW is not an error (the
    /// command completed, e.g. a power-on while already powered); only a
    /// line stuck LOW past the ceiling is.
    pub async fn wait_two_phase(&mut self) -> Result<(bool, u64), BusyError> {
        let start = Instant::now();
        let saw_low = embassy_time::with_timeout(Duration::from_secs(1), self.busy.wait_for_low())
            .await
            .is_ok();
        if saw_low {
            embassy_time::with_timeout(Duration::from_secs(30), self.busy.wait_for_high())
                .await
                .map_err(|_| BusyError::TimedOut)?
                .map_err(|_| BusyError::TimedOut)?;
        }
        Ok((saw_low, start.elapsed().as_millis()))
    }

    /// Raw BUSY level sample, for bring-up probes that need the idle level
    /// rather than an edge wait (`None` if the pin read errors).
    pub fn busy_is_high(&mut self) -> Option<bool> {
        self.busy.is_high().ok()
    }

    pub fn deselect_display(&mut self) {
        self.deselect();
    }

    pub fn spi_mut(&mut self) -> &mut SPI {
        &mut self.spi
    }

    fn select_command(&mut self) {
        let _ = self.dc.set_low();
        let _ = self.cs.set_low();
    }

    fn deselect(&mut self) {
        let _ = self.cs.set_high();
    }
}

impl<'d, CS, DC, BUSY, RST> EpdBus<DirectSpiDmaBus<'d>, CS, DC, BUSY, RST>
where
    CS: OutputPin,
    DC: OutputPin,
    BUSY: InputPin + Wait,
    RST: OutputPin,
{
    /// Fill the SPI DMA TX buffer in place and send the returned byte count as
    /// part of an active RAM write (`begin_ram_write` .. `end_ram_write`).
    pub async fn ram_chunk_with(
        &mut self,
        fill: impl FnOnce(&mut [u8]) -> usize,
    ) -> Result<(), esp_hal::spi::Error> {
        self.spi.write_in_place(fill).await
    }
}
