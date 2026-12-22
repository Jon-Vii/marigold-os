//! Panel flush backends behind the display task's seam.
//!
//! The display task drives four operations — `init_panel`, `flush`,
//! `prestage_previous`, `sleep_panel` — plus the shared `Epd` bus type.
//! Which controller implements them is a compile-time device choice; the
//! task never sees command bytes or RAM-plane names. Both controllers keep
//! a previous-frame plane for differential fast refreshes (SSD1677: RED
//! RAM; UC8253: DTM1), which is what `prestage_previous` and `flush`'s
//! `prev_staged` speak to. Both also write a page into their new-frame
//! plane ahead of need (`stage_frame`: BW RAM on the SSD1677, DTM2 on the
//! UC8253) and refresh onto it without streaming it again (`flush_staged`),
//! for `crate::next_page`.

use esp_hal::gpio::{Input, Output};
use hal_ext::spi_dma::DirectSpiDmaBus;

#[cfg(not(feature = "device-x3"))]
mod ssd1677;
#[cfg(feature = "device-x3")]
mod uc8253;

#[cfg(not(feature = "device-x3"))]
pub(crate) use ssd1677::{
    flush, flush_staged, init_panel, init_panel_wake, prestage_previous, sleep_panel, stage_frame,
};
#[cfg(feature = "device-x3")]
pub(crate) use uc8253::{
    flush, flush_staged, init_panel, init_panel_wake, prestage_previous, sleep_panel, stage_frame,
};

pub(crate) type Epd = hal_ext::spi_dma::EpdBus<
    DirectSpiDmaBus<'static>,
    Output<'static>,
    Output<'static>,
    Input<'static>,
    Output<'static>,
>;

pub(crate) type SpiError = <DirectSpiDmaBus<'static> as embedded_hal_async::spi::ErrorType>::Error;

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum PanelError {
    Spi(SpiError),
    Busy(hal_ext::spi_dma::BusyError),
}

impl From<esp_hal::spi::Error> for PanelError {
    fn from(value: esp_hal::spi::Error) -> Self {
        Self::Spi(value)
    }
}

impl From<hal_ext::spi_dma::BusyError> for PanelError {
    fn from(value: hal_ext::spi_dma::BusyError) -> Self {
        Self::Busy(value)
    }
}
