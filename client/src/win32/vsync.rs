//! Estimate the next DWM refresh in the client's QPC domain. Only a
//! period and a relative phase cross the wire, never a machine clock.
use std::{cell::Cell, time::Instant};
use windows_sys::Win32::{
    Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo},
    System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
};

#[derive(Clone, Copy)]
struct Timing {
    at: Instant,
    period_us: u16,
    until_us: u16,
}

fn sample(at: Instant) -> Option<Timing> {
    // SAFETY: these calls write into initialized caller-owned values. DWM
    // requires a null HWND for global compositor timing on Windows 8.1+.
    let mut qpc = 0;
    let mut freq = 0;
    let mut info: DWM_TIMING_INFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<DWM_TIMING_INFO>() as u32;
    if unsafe {
        QueryPerformanceCounter(&mut qpc) == 0
            || QueryPerformanceFrequency(&mut freq) == 0
            || DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut info) < 0
    } || qpc <= 0
        || freq <= 0
        || info.qpcVBlank == 0
        || info.qpcRefreshPeriod == 0
    {
        return None;
    }
    let ticks = i128::from(info.qpcRefreshPeriod);
    let phase = (i128::from(info.qpcVBlank) - i128::from(qpc)).rem_euclid(ticks);
    let us = |n: i128| (n * 1_000_000 + i128::from(freq) / 2) / i128::from(freq);
    let period_us = u16::try_from(us(ticks)).ok()?;
    if !(2_000..=50_000).contains(&period_us) {
        return None;
    }
    Some(Timing {
        at,
        period_us,
        until_us: us(phase) as u16,
    })
}

pub(super) fn phase() -> (u16, u16) {
    // Query DWM at most once a second per receiver thread, including on
    // systems without composition. Reconnect and monitor changes converge.
    thread_local! {
        static LAST: Cell<Option<(Instant,Option<Timing>)>>=const { Cell::new(None) };
    }
    let now = Instant::now();
    let cached = LAST.with(|cache| {
        if let Some((then, timing)) = cache.get()
            && now.duration_since(then).as_secs() == 0
        {
            return timing;
        }
        let timing = sample(now);
        cache.set(Some((now, timing)));
        timing
    });
    let Some(t) = cached else { return (0, 0) };
    let period = u128::from(t.period_us);
    let elapsed = now.duration_since(t.at).as_micros() % period;
    let phase = (period + u128::from(t.until_us) - elapsed) % period;
    (
        t.period_us,
        if phase == 0 {
            t.period_us
        } else {
            phase as u16
        },
    )
}
