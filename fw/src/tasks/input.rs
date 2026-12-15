use crate::light_sleep::{self, Hold};
use crate::{Button, InputEvent, INPUT_EVENTS};
use embassy_futures::select::select;
#[cfg(not(feature = "device-x3"))]
use embassy_time::Duration;
use embassy_time::{Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcCalScheme, AdcPin};
use esp_hal::gpio::Input;
#[cfg(not(feature = "device-x3"))]
use esp_hal::peripherals::GPIO0;
use esp_hal::peripherals::{ADC1, APB_SARADC, GPIO1, GPIO2};
#[cfg(feature = "device-x3")]
use portable_atomic::{AtomicU32, Ordering};

type BoardAdc = ADC1<'static>;
type BoardAdcDriver = Adc<'static, BoardAdc, esp_hal::Blocking>;

/// The X3's fuel gauge on the shared I2C bus (GPIO0/GPIO20). The X4 has no
/// gauge; its battery comes from the aux ADC below.
#[cfg(feature = "device-x3")]
pub type BatteryGauge =
    hal_ext::bq27220::Bq27220<esp_hal::i2c::master::I2c<'static, esp_hal::Async>>;

// 15 ms polling; the tick-based constants below are scaled to keep their
// wall-clock behavior. The chip light-sleeps between polls (see
// crate::light_sleep). Next on either ladder and the Power button wake it
// the moment they go low, but the buttons higher on the ladders sit at
// voltages that read high, so only a poll sees them, and a tap shorter
// than the gap between polls can fall between two. Slowing the poll to
// 40 ms while idle missed half of the 20-30 ms taps (Nov 2026).
const POLL_MS: u64 = 15;
// In standby (the sleep screen is up, deep sleep has not begun) only the
// Power button is listened to. Pressing it ends the chip's light sleep at
// once, so while the chip is sleeping between polls they can be far apart.
// A chip kept awake (by a USB host) polls every STANDBY_AWAKE_POLL_MS.
const STANDBY_POLL_MS: u64 = 2_000;
const STANDBY_AWAKE_POLL_MS: u64 = 40;
const CALIBRATION_ONLY: bool = false;
const RAW_LOG_ENABLED: bool = false;
const DEBOUNCE_TICKS: u8 = 2;
// On the X4 a ladder press lands on its final reading within a millisecond
// and does not bounce (1 ms traces, October 2026), so a press is confirmed
// by a second reading 2 ms after the first rather than a whole poll later:
// 0-17 ms from press to event instead of 15-30. Releases do chatter: the
// front-right button read between 6 and 455 for up to 24 ms before going
// idle, always in its own band or in none. So a release waits for three
// idle polls (30-45 ms), and chatter can't end a press and start another.
// The X3's ladders have not been traced and keep two polls each way.
#[cfg(not(feature = "device-x3"))]
const FAST_PRESS: bool = true;
#[cfg(feature = "device-x3")]
const FAST_PRESS: bool = false;
const PRESS_CONFIRM_MS: u64 = 2;
const RELEASE_TICKS: u8 = if FAST_PRESS { 3 } else { DEBOUNCE_TICKS };
// ~480 ms between held-button repeats, matching the fast-refresh settle
// cadence so one repeat advances one displayed page.
const REPEAT_COOLDOWN_TICKS: u8 = 32;
const NAV_BACK_MIN_MV: u16 = 2400;
const NAV_BACK_MAX_MV: u16 = 2700;
const RAW_LOG_TICKS: u8 = 67;
/// Interval between X4 battery ADC samples while active. Matches the X3
/// fuel-gauge cadence and avoids sampling GPIO0 on every 15 ms tick.
#[cfg(not(feature = "device-x3"))]
const BATTERY_SAMPLE_SECS: u64 = 30;
/// `APB_SARADC.CTRL.XPD_SAR_FORCE` encodings on ESP32-C3.
const XPD_SAR_BY_FSM: u8 = 0b00;
const XPD_SAR_FORCE_OFF: u8 = 0b10;
const XPD_SAR_FORCE_ON: u8 = 0b11;
/// Settling wait after enabling the SAR ADC analog front-end (`XPD_SAR_FORCE =
/// 0b11`) before starting a conversion.
const SAR_SETTLE_US: u32 = 10;
/// Safety iteration bound for a single hardware ADC conversion (~10-15 µs).
const ADC_POLL_MAX_ITERS: u32 = 20_000;
#[cfg(feature = "device-x3")]
static CACHED_GAUGE: AtomicU32 = AtomicU32::new(100 << 16);

#[cfg(not(feature = "device-x3"))]
struct BatteryTracker {
    next_sample_at: Option<Instant>,
    /// EMA-filtered pack voltage in millivolts.
    filtered_mv: Option<u16>,
    /// Most recent median raw aux ADC reading (mV, before 2x divider).
    last_aux: u16,
}

#[cfg(not(feature = "device-x3"))]
impl BatteryTracker {
    const fn new() -> Self {
        Self {
            next_sample_at: None,
            filtered_mv: None,
            last_aux: 0,
        }
    }

    fn due(&self) -> bool {
        self.next_sample_at.is_none_or(|due| Instant::now() >= due)
    }

    fn invalidate(&mut self) {
        self.next_sample_at = None;
        self.filtered_mv = None;
    }

    fn record_aux(&mut self, aux_median: u16) -> (u16, u8, u16) {
        let raw_mv = battery_mv(aux_median);
        #[cfg(feature = "bench-unplug")]
        crate::tasks::bench_unplug::battery_sample(raw_mv);
        let filtered = match self.filtered_mv {
            Some(prev) => ((u32::from(prev) * 3 + u32::from(raw_mv) + 2) / 4) as u16,
            None => raw_mv,
        };
        self.filtered_mv = Some(filtered);
        self.last_aux = aux_median;
        self.next_sample_at = Some(Instant::now() + Duration::from_secs(BATTERY_SAMPLE_SECS));
        (
            filtered,
            app_core::lipo_battery_percent(filtered),
            aux_median,
        )
    }

    fn cached(&self) -> (u16, u8, u16) {
        let mv = self.filtered_mv.unwrap_or(0);
        (mv, app_core::lipo_battery_percent(mv), self.last_aux)
    }
}

#[cfg(feature = "device-x3")]
struct BatteryTracker;

#[cfg(feature = "device-x3")]
impl BatteryTracker {
    const fn new() -> Self {
        Self
    }

    fn due(&self) -> bool {
        false
    }

    fn invalidate(&mut self) {}
}

#[derive(Clone, Copy)]
struct Band {
    min: u16,
    max: u16,
    button: HardwareButton,
}

pub struct InputPins {
    pub power: Input<'static>,
    /// X4 only: battery voltage on the GPIO0 ADC divider. On the X3 GPIO0 is
    /// I2C SCL, so the aux channel does not exist and the gauge replaces it.
    #[cfg(not(feature = "device-x3"))]
    pub aux_pin: AdcPin<GPIO0<'static>, BoardAdc, AdcCalCurve<BoardAdc>>,
    pub nav_pin: AdcPin<GPIO1<'static>, BoardAdc, AdcCalCurve<BoardAdc>>,
    pub page_pin: AdcPin<GPIO2<'static>, BoardAdc, AdcCalCurve<BoardAdc>>,
}

#[derive(Clone, Copy)]
struct RawSample {
    aux: u16,
    nav: u16,
    page: u16,
}

struct StableButton {
    candidate: Option<HardwareButton>,
    current: Option<HardwareButton>,
    ticks: u8,
    cooldown: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HardwareButton {
    Back,
    Confirm,
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum FrontLayout {
    BackConfirmLeftRight,
    BackConfirmRightLeft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum SideLayout {
    PrevNext,
    NextPrev,
}

const FRONT_LAYOUT: FrontLayout = FrontLayout::BackConfirmLeftRight;
const SIDE_LAYOUT: SideLayout = SideLayout::PrevNext;

const NAV: &[Band] = &[
    // X4 front-button ladder on GPIO1. These bands scale Adafruit's current
    // 16-bit CircuitPython X4 thresholds to the 12-bit esp-hal ADC reads.
    Band {
        min: NAV_BACK_MIN_MV,
        max: NAV_BACK_MAX_MV,
        button: HardwareButton::Back,
    },
    Band {
        min: 1800,
        max: 2150,
        button: HardwareButton::Confirm,
    },
    Band {
        min: 1000,
        max: 1250,
        button: HardwareButton::Left,
    },
    Band {
        min: 0,
        max: 100,
        button: HardwareButton::Right,
    },
];

const PAGE: &[Band] = &[
    // X4 side-button ladder on GPIO2, scaled from Adafruit's thresholds.
    Band {
        min: 1500,
        max: 1800,
        button: HardwareButton::Up,
    },
    Band {
        min: 0,
        max: 100,
        button: HardwareButton::Down,
    },
];

#[embassy_executor::task]
pub async fn run(mut adc: BoardAdcDriver, mut pins: InputPins) {
    esp_println::println!("input: started");
    // `Adc::new()` leaves `XPD_SAR_FORCE = 0b11` permanently on; power the
    // SAR analog front-end down until the first conversion burst.
    sar_adc_power_off();

    // Wake from deep sleep is a reboot triggered by this same button. If it
    // is still held when polling starts (~1 s after wake), treat that as the
    // wake press already consumed: report Power only after a release and a
    // new press. Otherwise a held button reads as a fresh press and sends the
    // device straight back to sleep, in a loop for as long as it is held.
    let held_at_start = pins.power.is_low();
    let mut last_power = held_at_start;
    let mut power_ticks = if held_at_start { DEBOUNCE_TICKS } else { 0 };
    let mut nav_stable = StableButton::new();
    let mut page_stable = StableButton::new();
    let mut raw_log_ticks = 0u8;
    let mut reported_percent: Option<u8> = None;
    let mut battery_seeded = false;
    let mut battery = BatteryTracker::new();
    let mut was_standby = false;
    let mut standby_sleeps = 0;

    loop {
        let standby = light_sleep::standby();
        let poll_ms = if standby {
            let (_, sleeps) = light_sleep::stats();
            let slept_since_last_poll = core::mem::replace(&mut standby_sleeps, sleeps) != sleeps;
            // A press being debounced keeps the fast poll.
            if power_ticks > 0 || pins.power.is_low() {
                POLL_MS
            } else if slept_since_last_poll {
                STANDBY_POLL_MS
            } else {
                STANDBY_AWAKE_POLL_MS
            }
        } else {
            POLL_MS
        };
        // Sampling runs the ADC, so the chip may only sleep while this
        // task waits for its next poll.
        light_sleep::BUTTON_WAKE.reset();
        light_sleep::release(Hold::Input);
        select(
            Timer::after_millis(poll_ms),
            light_sleep::BUTTON_WAKE.wait(),
        )
        .await;
        light_sleep::hold(Hold::Input);
        #[cfg(feature = "bench-serial")]
        crate::crumbs::feed();

        if standby {
            // The ladders are not read: nothing but Power wakes the reader,
            // and the ADC stays off. A press of Power is reported with a
            // fresh battery reading, since the wake paints it.
            was_standby = true;
            let power_pressed = debounce_active_low(pins.power.is_low(), &mut power_ticks);
            if power_pressed && !last_power {
                battery.invalidate();
                let (battery_mv, raw_percent, sample) =
                    sample_all_with_battery(&mut adc, &mut pins, &mut battery);
                reported_percent = None;
                let percent = stable_percent(&mut reported_percent, raw_percent);
                emit(Some(Button::Power), sample, battery_mv, percent);
                log_input(Some(Button::Power), sample);
            }
            last_power = power_pressed;
            continue;
        }
        if core::mem::take(&mut was_standby) {
            // Back from standby: a ladder button held through the wake is
            // not a press.
            nav_stable = StableButton::new();
            page_stable = StableButton::new();
        }

        let (battery_mv, raw_percent, sample) = if battery.due() {
            sample_all_with_battery(&mut adc, &mut pins, &mut battery)
        } else {
            let (nav, page) = sample_ladders(&mut adc, &mut pins);
            let (battery_mv, raw_percent, aux) = cached_power(&battery);
            (battery_mv, raw_percent, RawSample { aux, nav, page })
        };
        if RAW_LOG_ENABLED {
            raw_log_ticks = raw_log_ticks.wrapping_add(1);
            if raw_log_ticks >= RAW_LOG_TICKS {
                raw_log_ticks = 0;
                esp_println::println!(
                    "input raw: gpio0={} gpio1={} gpio2={}",
                    sample.aux,
                    sample.nav,
                    sample.page,
                );
            }
        }

        if CALIBRATION_ONLY {
            continue;
        }

        let percent = stable_percent(&mut reported_percent, raw_percent);

        // The app boots with a placeholder 100% battery and only learns the
        // real charge from a Sample, which otherwise rides on a button press.
        // Push one button-less reading now so the first screen after a wake
        // (deep sleep is terminal -- wake is a cold boot) shows the true
        // charge instead of a flat 100%.
        if !battery_seeded {
            emit(None, sample, battery_mv, percent);
            battery_seeded = true;
            esp_println::println!("input: battery seeded ({} mV, {}%)", battery_mv, percent);
        }

        let power_pressed = debounce_active_low(pins.power.is_low(), &mut power_ticks);
        if power_pressed && !last_power {
            emit(Some(Button::Power), sample, battery_mv, percent);
            log_input(Some(Button::Power), sample);
        }
        last_power = power_pressed;

        let nav_reading = classify(sample.nav, NAV);
        let nav = if nav_stable.starts_press(nav_reading) {
            Timer::after_millis(PRESS_CONFIRM_MS).await;
            let again = classify(sample_one_pin(&mut adc, &mut pins.nav_pin), NAV);
            nav_stable.confirm(nav_reading, again)
        } else {
            nav_stable.update(nav_reading)
        };
        if let Some(nav) = nav {
            let StableEvent::Changed(hardware) = nav;
            let button = map_hardware(hardware);
            emit(Some(button), sample, battery_mv, percent);
            log_input(Some(button), sample);
        }

        let page_reading = classify(sample.page, PAGE);
        let page = if page_stable.starts_press(page_reading) {
            Timer::after_millis(PRESS_CONFIRM_MS).await;
            let again = classify(sample_one_pin(&mut adc, &mut pins.page_pin), PAGE);
            page_stable.confirm(page_reading, again)
        } else {
            page_stable.update(page_reading)
        };
        if let Some(page) = page {
            let StableEvent::Changed(hardware) = page;
            let button = map_hardware(hardware);
            emit(Some(button), sample, battery_mv, percent);
            log_input(Some(button), sample);
        }
    }
}

/// Read the cached battery telemetry without touching the ADC.
#[cfg(not(feature = "device-x3"))]
fn cached_power(battery: &BatteryTracker) -> (u16, u8, u16) {
    battery.cached()
}

#[cfg(feature = "device-x3")]
fn cached_power(_battery: &BatteryTracker) -> (u16, u8, u16) {
    let packed = CACHED_GAUGE.load(Ordering::Relaxed);
    let mv = packed as u16;
    let percent = (packed >> 16) as u8;
    (mv, percent, mv)
}

/// Power on the SAR ADC once, sample the battery channel (median-of-5 + EMA on
/// X4; cached fuel gauge on X3) together with both button ladders, then power
/// the SAR ADC back down.
fn sample_all_with_battery(
    adc: &mut BoardAdcDriver,
    pins: &mut InputPins,
    battery: &mut BatteryTracker,
) -> (u16, u8, RawSample) {
    sar_adc_power_on();
    #[cfg(not(feature = "device-x3"))]
    let (battery_mv, raw_percent, aux) = {
        let mut readings = [0u16; 5];
        for slot in readings.iter_mut() {
            *slot = read_adc_blocking(adc, &mut pins.aux_pin);
        }
        battery.record_aux(median5(readings))
    };
    #[cfg(feature = "device-x3")]
    let (battery_mv, raw_percent, aux) = cached_power(battery);
    let nav = read_adc_blocking(adc, &mut pins.nav_pin);
    let page = read_adc_blocking(adc, &mut pins.page_pin);
    sar_adc_power_off();
    (battery_mv, raw_percent, RawSample { aux, nav, page })
}

/// Fast path for the 15 ms empty poll: power on SAR ADC, read the two ladder
/// channels via tight hardware-ready polling, and power SAR ADC back off.
/// Placed in IRAM on X4 so 67 Hz idle wakes avoid flash-cache refill on the
/// hot conversion loop.
#[cfg_attr(not(feature = "device-x3"), esp_hal::ram)]
fn sample_ladders(adc: &mut BoardAdcDriver, pins: &mut InputPins) -> (u16, u16) {
    sar_adc_power_on();
    let nav = read_adc_blocking(adc, &mut pins.nav_pin);
    let page = read_adc_blocking(adc, &mut pins.page_pin);
    sar_adc_power_off();
    (nav, page)
}

fn sample_one_pin<P, CS>(adc: &mut BoardAdcDriver, pin: &mut AdcPin<P, BoardAdc, CS>) -> u16
where
    P: esp_hal::analog::adc::AdcChannel,
    CS: AdcCalScheme<BoardAdc>,
{
    sar_adc_power_on();
    let value = read_adc_blocking(adc, pin);
    sar_adc_power_off();
    value
}

#[cfg(not(feature = "device-x3"))]
fn median5(mut v: [u16; 5]) -> u16 {
    for i in 1..v.len() {
        let key = v[i];
        let mut j = i;
        while j > 0 && v[j - 1] > key {
            v[j] = v[j - 1];
            j -= 1;
        }
        v[j] = key;
    }
    v[2]
}

/// X3 battery telemetry is deliberately independent of the 15 ms button
/// scanner. The slow-changing gauge is sampled every 30 seconds and the
/// interrupt executor reads this cached word without touching I2C.
#[cfg(feature = "device-x3")]
#[embassy_executor::task]
pub async fn battery_run(mut gauge: BatteryGauge) {
    let mut failures = 0u32;
    loop {
        light_sleep::hold(Hold::Battery);
        let reading = gauge.read().await;
        light_sleep::release(Hold::Battery);
        match reading {
            Ok((mv, percent)) => {
                if failures > 0 {
                    esp_println::println!("battery: gauge recovered after {} failures", failures);
                    failures = 0;
                }
                CACHED_GAUGE.store(
                    u32::from(mv) | (u32::from(percent) << 16),
                    Ordering::Relaxed,
                );
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                esp_println::println!("battery: gauge read failed ({:?})", error);
            }
        }
        Timer::after_secs(30).await;
    }
}

/// ADC noise straddling a percent boundary makes the displayed battery
/// flip between adjacent values on every refresh. Hold the reported
/// percent until the raw reading moves at least two points.
fn stable_percent(reported: &mut Option<u8>, raw: u8) -> u8 {
    match reported {
        Some(current) if raw.abs_diff(*current) < 2 => *current,
        _ => {
            *reported = Some(raw);
            raw
        }
    }
}

fn emit(button: Option<Button>, sample: RawSample, battery_mv: u16, battery_percent: u8) {
    if let Some(_button) = button {
        crate::note_button_press();
        #[cfg(feature = "bench-serial")]
        light_sleep::trace::press(_button, false);
    }
    let event = InputEvent::Sample {
        button,
        aux_raw: sample.aux,
        nav_raw: sample.nav,
        page_raw: sample.page,
        battery_mv,
        battery_percent,
    };
    if INPUT_EVENTS.try_send(event).is_ok() {
        return;
    }
    let _ = INPUT_EVENTS.try_receive();
    if INPUT_EVENTS.try_send(event).is_err() {
        esp_println::println!("input: event queue full");
    }
}

/// The X4 senses battery through a 2x divider on the aux ADC. The X3 reads
/// true voltage from its gauge, so this lives only in the X4 build.
#[cfg(not(feature = "device-x3"))]
fn battery_mv(aux_mv: u16) -> u16 {
    aux_mv.saturating_mul(2)
}

fn log_input(button: Option<Button>, sample: RawSample) {
    esp_println::println!(
        "bench: input button={:?} aux={} nav={} page_raw={} t_ms={}",
        button,
        sample.aux,
        sample.nav,
        sample.page,
        Instant::now().as_millis(),
    );
}

enum StableEvent {
    Changed(HardwareButton),
}

impl StableButton {
    const fn new() -> Self {
        Self {
            candidate: None,
            current: None,
            ticks: 0,
            cooldown: 0,
        }
    }

    /// Whether `next`, read with no button down, starts a press that one
    /// more reading can confirm straight away.
    fn starts_press(&self, next: Option<HardwareButton>) -> bool {
        FAST_PRESS && self.current.is_none() && next.is_some()
    }

    /// The poll's reading `first` and the reading taken just after it: a
    /// press when they agree, otherwise the later one as an ordinary poll.
    fn confirm(
        &mut self,
        first: Option<HardwareButton>,
        again: Option<HardwareButton>,
    ) -> Option<StableEvent> {
        let (Some(button), true) = (first, again == first) else {
            return self.update(again);
        };
        self.cooldown = REPEAT_COOLDOWN_TICKS;
        self.candidate = Some(button);
        self.current = Some(button);
        self.ticks = DEBOUNCE_TICKS;
        Some(StableEvent::Changed(button))
    }

    fn update(&mut self, next: Option<HardwareButton>) -> Option<StableEvent> {
        self.cooldown = self.cooldown.saturating_sub(1);
        if next == self.candidate {
            self.ticks = self.ticks.saturating_add(1);
        } else {
            self.candidate = next;
            self.ticks = 1;
        }

        let needed = if self.candidate.is_none() {
            RELEASE_TICKS
        } else {
            DEBOUNCE_TICKS
        };
        if self.ticks < needed {
            return None;
        }

        if self.candidate != self.current {
            self.current = self.candidate;
            if let Some(current) = self.current {
                self.cooldown = REPEAT_COOLDOWN_TICKS;
                return Some(StableEvent::Changed(current));
            }
            self.cooldown = 0;
            return None;
        }

        let current = self.current?;
        if self.cooldown > 0 || !is_repeatable(current) {
            return None;
        }
        self.cooldown = REPEAT_COOLDOWN_TICKS;
        Some(StableEvent::Changed(current))
    }
}

fn is_repeatable(button: HardwareButton) -> bool {
    matches!(
        button,
        HardwareButton::Left | HardwareButton::Right | HardwareButton::Up | HardwareButton::Down
    )
}

fn debounce_active_low(raw_pressed: bool, ticks: &mut u8) -> bool {
    if raw_pressed {
        *ticks = ticks.saturating_add(1).min(DEBOUNCE_TICKS);
    } else {
        *ticks = ticks.saturating_sub(1);
    }
    *ticks == DEBOUNCE_TICKS
}

fn classify(value: u16, table: &[Band]) -> Option<HardwareButton> {
    for band in table {
        if value >= band.min && value <= band.max {
            return Some(band.button);
        }
    }
    None
}

fn map_hardware(button: HardwareButton) -> Button {
    match button {
        HardwareButton::Back => Button::Back,
        HardwareButton::Confirm => Button::Confirm,
        HardwareButton::Left => match FRONT_LAYOUT {
            FrontLayout::BackConfirmLeftRight => Button::Previous,
            FrontLayout::BackConfirmRightLeft => Button::Next,
        },
        HardwareButton::Right => match FRONT_LAYOUT {
            FrontLayout::BackConfirmLeftRight => Button::Next,
            FrontLayout::BackConfirmRightLeft => Button::Previous,
        },
        HardwareButton::Up => match SIDE_LAYOUT {
            SideLayout::PrevNext => Button::PagePrevious,
            SideLayout::NextPrev => Button::PageNext,
        },
        HardwareButton::Down => match SIDE_LAYOUT {
            SideLayout::PrevNext => Button::PageNext,
            SideLayout::NextPrev => Button::PagePrevious,
        },
    }
}

#[cfg_attr(not(feature = "device-x3"), esp_hal::ram)]
fn sar_adc_power_on() {
    #[allow(unsafe_code)]
    // SAFETY: `xpd_sar_force` is a 2-bit field (`0b11` = SW_ON).
    APB_SARADC::regs()
        .ctrl()
        .modify(|_, w| unsafe { w.xpd_sar_force().bits(XPD_SAR_FORCE_ON) });
    esp_hal::delay::Delay::new().delay_micros(SAR_SETTLE_US);
}

#[cfg_attr(not(feature = "device-x3"), esp_hal::ram)]
fn sar_adc_power_off() {
    // While Wi-Fi is active, hand SAR power back to the hardware FSM (`0b00`)
    // rather than forcing SW_OFF (`0b10`), so radio RF/PWDET calibration on
    // SAR2 is never blocked. Everywhere else (reading, light sleep, 1-hour
    // standby), force SW_OFF so the SAR analog front-end draws zero quiescent
    // current.
    let mode = if light_sleep::wifi_active() {
        XPD_SAR_BY_FSM
    } else {
        XPD_SAR_FORCE_OFF
    };
    #[allow(unsafe_code)]
    // SAFETY: `xpd_sar_force` is a 2-bit field (`0b00` = FSM, `0b10` = SW_OFF).
    APB_SARADC::regs()
        .ctrl()
        .modify(|_, w| unsafe { w.xpd_sar_force().bits(mode) });
}

#[cfg_attr(not(feature = "device-x3"), esp_hal::ram)]
fn read_adc_blocking<P, CS>(adc: &mut BoardAdcDriver, pin: &mut AdcPin<P, BoardAdc, CS>) -> u16
where
    P: esp_hal::analog::adc::AdcChannel,
    CS: AdcCalScheme<BoardAdc>,
{
    for _ in 0..ADC_POLL_MAX_ITERS {
        match adc.read_oneshot(pin) {
            Ok(value) => return value,
            Err(nb::Error::WouldBlock) => core::hint::spin_loop(),
            Err(_) => return 0,
        }
    }
    0
}
