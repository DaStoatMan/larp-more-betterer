//! Dynamic weather progression and seasonal schedule fixes, installed before
//! the title runs (`larp_game::hooks::Weather`).
//!
//! Community weather-transition fix (GPL-3.0-or-later); the
//! hooks here are rebased onto this tree's build table.
//!
//! All seasonal weather equivalences and cycle/subseason hashes are discovered
//! at runtime from the title's own loaded in-memory `SetEntry` / `CycleEntry` /
//! `DayPattern` tables — no title data tables or asset strings are embedded.
//!
//! The baked bindings use `env_enabled` and the build's weather hook table.
//! Set `LARP_WEATHER_SMOOTH=0` to disable fades while keeping the fixes.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_game::hooks::Weather;

const MAX_WEATHER_TYPES: usize = 256;
const MAX_SUBSEASONS: usize = 8;

const POST_MISSION_GRACE_SEC: f32 = 15.0;
const POST_SAVE_GRACE_SEC: f32 = 30.0;
const FREEROAM_TIMEOUT_SEC: f32 = 120.0;
const RECENT_WINDOW: Duration = Duration::from_secs(600);
const CLOCK_RUNNING_WINDOW: Duration = Duration::from_secs(5);

pub(crate) struct At {
    pub(crate) w: Weather,
    pub(crate) base: usize,
    pub(crate) globe_model: bool,
}

pub(crate) static AT: OnceLock<At> = OnceLock::new();

fn at() -> &'static At {
    AT.get().expect("weather hooks installed before title runs")
}

// Original trampolines populated by `larp_loader::detour`.
pub(crate) static ORIG_CLEAR_WEATHER_PERSIST: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_RESET_WEATHER_OVERRIDES: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_FIND_WEATHER_IN_SEASON: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_HANDOFF_TO_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_EVAL_OFFSET_HOURS: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_GET_PREV_DAY_PATTERN: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_UPDATE_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_UPDATE_OVERTIME: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_WEATHER_CLOCK_SAVE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ORIG_WEATHER_CLOCK_LOAD: AtomicUsize = AtomicUsize::new(0);

// Runtime equivalence map built once from the title's loaded `DayPattern` tables.
struct RuntimeSeasonMap {
    /// Generic (`arr_a`) index for a given seasonal (`arr_b`) index, or `-1`.
    b_to_a: [i16; MAX_WEATHER_TYPES],
    /// Seasonal (`arr_b`) index for `(generic_idx, subseason_rank)`, or `-1`.
    a_to_b: [[i16; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
    /// Whether a weather type appears in any of the four seasonal schedules (`arr_a` or `arr_b`).
    in_schedule: [bool; MAX_WEATHER_TYPES],
    /// True once at least one seasonal `DayPattern` entry populated `in_schedule`.
    any_populated: bool,
}

impl RuntimeSeasonMap {
    /// Returns true when `type_idx` is a valid weather type absent from all four
    /// normal seasonal schedules (e.g. scripted hurricane / chapter weather).
    fn is_scripted_only_weather(&self, type_idx: i32) -> bool {
        if !self.any_populated || type_idx < 0 {
            return false;
        }
        let idx = type_idx as usize;
        idx < MAX_WEATHER_TYPES && !self.in_schedule[idx]
    }
}

static SEASON_MAP: OnceLock<RuntimeSeasonMap> = OnceLock::new();

// Diagnostic counters (logged at powers of two / milestones).
static DAY0_WRAPS_FIXED: AtomicU32 = AtomicU32::new(0);

// Game-thread state.
static PENDING_SEASON_SYNC: AtomicBool = AtomicBool::new(true);
/// Tracks a weather type whose overtime persistence was explicitly cancelled via
/// `CLEAR_WEATHER_TYPE_PERSIST` mid-transition, or `-1` when none was cleared.
static EXPLICIT_OVER_CLEAR: AtomicI32 = AtomicI32::new(-1);

struct WatchdogState {
    last_story_rank: i32,
    prev_on_mission: u8,
    prev_active_presets: u32,
    mission_ended_at: Option<Instant>,
    last_save_at: Option<Instant>,
    last_clock_sec_key: i32,
    last_clock_adv_at: Option<Instant>,
    last_tick_at: Option<Instant>,
    lock_accum_sec: f32,
    tracked_lock_type: i32,
    tracked_frozen: u8,
}

impl Default for WatchdogState {
    fn default() -> Self {
        Self {
            last_story_rank: -2,
            prev_on_mission: 0,
            prev_active_presets: 0,
            mission_ended_at: None,
            last_save_at: None,
            last_clock_sec_key: -1,
            last_clock_adv_at: None,
            last_tick_at: None,
            lock_accum_sec: 0.0,
            tracked_lock_type: -2,
            tracked_frozen: 0,
        }
    }
}

static WATCHDOG: OnceLock<Mutex<WatchdogState>> = OnceLock::new();

fn watchdog() -> &'static Mutex<WatchdogState> {
    WATCHDOG.get_or_init(|| Mutex::new(WatchdogState::default()))
}

// ---------------------------------------------------------------------------
// Title binary layouts (verified against build b99f876b)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DateTime {
    weekday: i32,
    day: i32,    // 1..=31
    month: i32,  // 0..=11
    year: i32,   // >= 1970
    hour: i32,   // 0..=23
    minute: i32, // 0..=59
    second: i32, // 0..=59
    ms: i32,     // 0..=999
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct SeasonDayState {
    cycle_idx: u32,
    season_idx: u32,
    day_idx: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WeatherEvalOut {
    prev_type: u32,
    next_type: u32,
    interp: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CycleEntry {
    hash: u32,
    day_of_year: i32,
    days: *const u32,
    count: u16,
    capacity: u16,
    _pad: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SetEntry {
    hash: u32,
    _pad0: u32,
    cycles: *const CycleEntry,
    count: u16,
    capacity: u16,
    _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DayPattern {
    _header: [u8; 16],
    arr_a: *const u32,
    count_a: u16,
    _cap_a: u16,
    _pad_a: u32,
    arr_b: *const u32,
    count_b: u16,
    _cap_b: u16,
    _pad_b: u32,
    cum_times: *const f32,
    count_t: u16,
    _cap_t: u16,
    _pad_t: u32,
    _tail: [u8; 16],
}

const _: () = assert!(std::mem::size_of::<DateTime>() == 32);
const _: () = assert!(std::mem::size_of::<CycleEntry>() == 40);
const _: () = assert!(std::mem::size_of::<SetEntry>() == 24);
const _: () = assert!(std::mem::size_of::<DayPattern>() == 80);

// ---------------------------------------------------------------------------
// Memory & title call helpers
// ---------------------------------------------------------------------------

/// # Safety
/// `addr` must be readable for `T`.
unsafe fn get<T: Copy>(addr: usize) -> T {
    unsafe { (addr as *const T).read_unaligned() }
}

/// # Safety
/// `addr` must be writable for `T`.
unsafe fn put<T>(addr: usize, value: T) {
    unsafe { (addr as *mut T).write_unaligned(value) }
}

#[path = "../globes.rs"]
mod globes;

impl At {
    unsafe fn refresh_globe(&self) {
        if !self.globe_model {
            return;
        }
        const GLOBE: u64 = 0x0029_240b_6bd0_d6a0;
        unsafe {
            let lookup: extern "system" fn(u64, *mut u32, u32) -> usize =
                std::mem::transmute(self.f(0x00bf810));
            let mut index = 0x3f_ffff;
            let model = lookup(GLOBE, &mut index, 0);
            if model != 0
                && get::<u64>(model + 0x60) == GLOBE
                && get::<u32>(model + 0x48) == 0x409a_e3fc
                && get::<f32>(model + 0x3c) == 60.0
            {
                put(model + 0x3c, 32.0_f32);
                tracing::info!("lighting: using the close globe model inside the stable near range");
            }
        }
    }

    fn g(&self, rva: usize) -> usize {
        self.base + rva
    }

    fn f(&self, rva: usize) -> usize {
        self.base + rva
    }

    unsafe fn lock_mutex(&self) {
        let f: extern "system" fn(usize) = unsafe { std::mem::transmute(self.f(self.w.calls.lock_mutex)) };
        f(self.g(self.w.globals.script_mutex));
    }

    unsafe fn unlock_mutex(&self) {
        let f: extern "system" fn(usize) = unsafe { std::mem::transmute(self.f(self.w.calls.unlock_mutex)) };
        f(self.g(self.w.globals.script_mutex));
    }

    unsafe fn lock_weather_mutex(&self) {
        let f: extern "system" fn(usize) = unsafe { std::mem::transmute(self.f(self.w.calls.lock_mutex)) };
        f(self.g(self.w.globals.weather_mutex));
    }

    unsafe fn unlock_weather_mutex(&self) {
        let f: extern "system" fn(usize) = unsafe { std::mem::transmute(self.f(self.w.calls.unlock_mutex)) };
        f(self.g(self.w.globals.weather_mutex));
    }

    unsafe fn condition_is_active(&self, hash: u32) -> bool {
        let f: extern "system" fn(u32) -> u8 =
            unsafe { std::mem::transmute(self.f(self.w.calls.condition_is_active)) };
        f(hash) != 0
    }

    unsafe fn get_ms_per_game_min(&self) -> i32 {
        let f: extern "system" fn() -> i32 = unsafe { std::mem::transmute(self.f(self.w.calls.get_ms_per_game_min)) };
        f()
    }

    unsafe fn eval_dynamic_at_date(&self, dt: *mut DateTime, sd: *mut SeasonDayState, out: *mut WeatherEvalOut) {
        let f: extern "system" fn(*mut DateTime, *mut SeasonDayState, *mut WeatherEvalOut) -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.eval_dynamic_at_date)) };
        f(dt, sd, out);
    }

    unsafe fn set_weather_cycle_season(&self, cycle_hash: u32, season_hash: u32) {
        let f: extern "system" fn(u32, u32) =
            unsafe { std::mem::transmute(self.f(self.w.calls.set_weather_cycle_season)) };
        f(cycle_hash, season_hash);
    }

    unsafe fn clear_forced_weather(&self) {
        let f: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.clear_forced_weather)) };
        f();
    }

    unsafe fn start_overtime_weather(&self, type_idx: u32, dur_sec: f32, persist_after: u8) {
        let f: extern "system" fn(u32, f32, u8) =
            unsafe { std::mem::transmute(self.f(self.w.calls.start_overtime_weather)) };
        f(type_idx, dur_sec, persist_after);
    }

    unsafe fn find_segment_end_time(&self, state: *const SeasonDayState, frac_day: f32) -> f32 {
        let f: extern "system" fn(*const SeasonDayState, f32) -> f32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.find_segment_end_time)) };
        f(state, frac_day)
    }

    unsafe fn find_segment_start_time(&self, state: *const SeasonDayState, frac_day: f32) -> f32 {
        let f: extern "system" fn(*const SeasonDayState, f32) -> f32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.find_segment_start_time)) };
        f(state, frac_day)
    }

    unsafe fn get_time_scale_for_tod(&self, frac_day: f32) -> f32 {
        let f: extern "system" fn(f32) -> f32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.get_time_scale_for_tod)) };
        f(frac_day)
    }

    unsafe fn frac_day_to_hms(&self, frac_day: f32, h: *mut u32, m: *mut u32, s: *mut u32) {
        let f: extern "system" fn(f32, *mut u32, *mut u32, *mut u32) =
            unsafe { std::mem::transmute(self.f(self.w.calls.frac_day_to_hms)) };
        f(frac_day, h, m, s);
    }

    unsafe fn diff_seconds(&self, a: *const DateTime, b: *const DateTime) -> i32 {
        let f: extern "system" fn(*const DateTime, *const DateTime) -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.diff_seconds)) };
        f(a, b)
    }

    unsafe fn add_seconds(&self, dt: *mut DateTime, seconds: i32) {
        let f: extern "system" fn(*mut DateTime, i32) -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.add_seconds)) };
        f(dt, seconds);
    }

    unsafe fn add_days(&self, dt: *mut DateTime, days: i32) {
        let f: extern "system" fn(*mut DateTime, i32) -> u64 =
            unsafe { std::mem::transmute(self.f(self.w.calls.add_days)) };
        f(dt, days);
    }

    unsafe fn epoch_seconds(&self, dt: *const DateTime, epoch_year: u32) -> i32 {
        let f: extern "system" fn(*const DateTime, u32) -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.epoch_seconds)) };
        f(dt, epoch_year)
    }

    unsafe fn days_since_year(&self, dt: *const DateTime, epoch_year: u32) -> i32 {
        let f: extern "system" fn(*const DateTime, u32) -> i32 =
            unsafe { std::mem::transmute(self.f(self.w.calls.days_since_year)) };
        f(dt, epoch_year)
    }
}

fn time_of_day_fraction(dt: &DateTime) -> f32 {
    let h = dt.hour as f32
        + (dt.minute as f32) / 60.0
        + (dt.second as f32) / 3600.0
        + (dt.ms as f32) / 3_600_000.0;
    h / 24.0
}

fn window_night(c: &DateTime) -> u32 {
    const START: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let y = c.year - 1;
    let leap = c.year % 4 == 0 && (c.year % 100 != 0 || c.year % 400 == 0);
    let date = 365 * y + y / 4 - y / 100 + y / 400 + START[c.month as usize]
        + i32::from(leap && c.month >= 2) + c.day;
    (date - i32::from(c.hour < 12)) as u32
}

fn window_state(c: &DateTime) -> u32 {
    let hours_from_noon = (time_of_day_fraction(c) * 24.0 - 12.0).abs();
    let t = ((hours_from_noon - 5.0) / 2.0).clamp(0.0, 1.0);
    let fade = (t * t * (3.0 - 2.0 * t) * 255.0).round() as u32;
    window_night(c) | (fade << 24)
}

#[derive(Default)]
struct WindowClock {
    previous: Option<(u32, i32)>,
    offset: i32,
}

impl WindowClock {
    fn sample(&mut self, clock: &DateTime) -> u32 {
        let state = window_state(clock);
        let night = state & 0x00ff_ffff;
        let day = night + u32::from(clock.hour < 12);
        if let Some((prev, hour)) = self.previous.replace((day, clock.hour)) {
            if day == prev {
                if hour >= 18 && clock.hour < 6 {
                    self.offset = self.offset.wrapping_add(1);
                } else if hour < 6 && clock.hour >= 18 {
                    self.offset = self.offset.wrapping_sub(1);
                }
            } else if day.abs_diff(prev) > 1 {
                self.offset = 0;
            }
        }
        (state & 0xff00_0000) | (night.wrapping_add_signed(self.offset) & 0x00ff_ffff)
    }
}

fn clock_is_valid(c: &DateTime) -> bool {
    (1970..2600).contains(&c.year)
        && (0..12).contains(&c.month)
        && (1..=31).contains(&c.day)
        && (0..24).contains(&c.hour)
        && (0..60).contains(&c.minute)
        && (0..60).contains(&c.second)
}

unsafe fn weather_tables_ready(t: &At) -> bool {
    let g = &t.w.globals;
    let set_count = unsafe { get::<u16>(t.g(g.weather_set_count)) };
    let pat_count = unsafe { get::<u16>(t.g(g.day_patterns_count)) };
    let sets = unsafe { get::<*const SetEntry>(t.g(g.weather_sets_ptr)) };
    let pats = unsafe { get::<*const DayPattern>(t.g(g.day_patterns_ptr)) };
    if set_count < 4 || pat_count == 0 || sets.is_null() || pats.is_null() {
        return false;
    }
    let ci = unsafe { get::<u32>(t.g(g.active_cycle_idx)) };
    let si = unsafe { get::<u32>(t.g(g.active_season_idx)) };
    if ci >= u32::from(set_count) {
        return false;
    }
    let set = unsafe { *sets.add(ci as usize) };
    if set.cycles.is_null() || si >= u32::from(set.count) {
        return false;
    }
    let cyc = unsafe { *set.cycles.add(si as usize) };
    !cyc.days.is_null() && cyc.count > 0
}

unsafe fn get_active_preset_count(t: &At) -> u32 {
    let mgr = unsafe { get::<usize>(t.g(t.w.globals.atmos_preset_mgr_ptr)) };
    if mgr == 0 {
        return 0;
    }
    unsafe { get::<u32>(mgr + 4) }
}

/// Builds the generic <-> seasonal weather equivalence map once from the
/// title's loaded in-memory `DayPattern` `arr_a` / `arr_b` pairs.
unsafe fn ensure_season_map(t: &At) -> &'static RuntimeSeasonMap {
    SEASON_MAP.get_or_init(|| {
        let mut map = RuntimeSeasonMap {
            b_to_a: [-1; MAX_WEATHER_TYPES],
            a_to_b: [[-1; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
            in_schedule: [false; MAX_WEATHER_TYPES],
            any_populated: false,
        };
        let g = &t.w.globals;
        let set_count = unsafe { get::<u16>(t.g(g.weather_set_count)) }.min(4);
        let pat_count = usize::from(unsafe { get::<u16>(t.g(g.day_patterns_count)) });
        let sets = unsafe { get::<*const SetEntry>(t.g(g.weather_sets_ptr)) };
        let pats = unsafe { get::<*const DayPattern>(t.g(g.day_patterns_ptr)) };
        if sets.is_null() || pats.is_null() || pat_count == 0 {
            return map;
        }
        for ci in 0..usize::from(set_count) {
            let set = unsafe { *sets.add(ci) };
            if set.cycles.is_null() {
                continue;
            }
            let sub_count = usize::from(set.count).min(2);
            for si in 0..sub_count {
                let rank = ci * 2 + si;
                if rank >= MAX_SUBSEASONS {
                    continue;
                }
                let cyc = unsafe { *set.cycles.add(si) };
                if cyc.days.is_null() {
                    continue;
                }
                for d in 0..usize::from(cyc.count) {
                    let pat_idx = unsafe { *cyc.days.add(d) } as usize;
                    if pat_idx >= pat_count {
                        continue;
                    }
                    let pat = unsafe { *pats.add(pat_idx) };
                    if !pat.arr_a.is_null() {
                        for j in 0..usize::from(pat.count_a) {
                            let a = unsafe { *pat.arr_a.add(j) } as usize;
                            if a < MAX_WEATHER_TYPES {
                                map.in_schedule[a] = true;
                                map.any_populated = true;
                            }
                        }
                    }
                    if !pat.arr_b.is_null() {
                        for j in 0..usize::from(pat.count_b) {
                            let b = unsafe { *pat.arr_b.add(j) } as usize;
                            if b < MAX_WEATHER_TYPES {
                                map.in_schedule[b] = true;
                                map.any_populated = true;
                            }
                        }
                    }
                    if pat.arr_a.is_null() || pat.arr_b.is_null() {
                        continue;
                    }
                    let n = usize::from(pat.count_a.min(pat.count_b));
                    for j in 0..n {
                        let a = unsafe { *pat.arr_a.add(j) } as usize;
                        let b = unsafe { *pat.arr_b.add(j) } as usize;
                        if a < MAX_WEATHER_TYPES && b < MAX_WEATHER_TYPES {
                            if map.b_to_a[b] < 0 {
                                map.b_to_a[b] = a as i16;
                            }
                            if map.a_to_b[a][rank] < 0 {
                                map.a_to_b[a][rank] = b as i16;
                            }
                        }
                    }
                }
            }
        }
        map
    })
}

unsafe fn is_scripted_only_weather(t: &At, type_idx: i32) -> bool {
    if type_idx < 0 || !unsafe { weather_tables_ready(t) } {
        return false;
    }
    unsafe { ensure_season_map(t) }.is_scripted_only_weather(type_idx)
}

#[inline]
fn is_mission_or_preset_active(on_mission: u8, active_presets: u32) -> bool {
    on_mission != 0 || active_presets > 0
}

/// Matches `FUN_142371b40`'s exact completion threshold.
#[inline]
fn overtime_will_complete(over_rem_ms: f32, dur_ms: f32, dt: f32) -> bool {
    let next_rem = over_rem_ms - 1000.0 * dt;
    let ratio = next_rem / dur_ms;
    let interp = if ratio < 0.0 { 1.0 } else { 1.0 - ratio.min(1.0) };
    interp >= 1.0
}

/// Whether an overtime transition started with `bPersist=0` (exposed by Fix 1)
/// should still persist on completion because a mission, atmosphere preset, or
/// scripted-only non-seasonal weather (e.g. hurricane) owns it and no script
/// explicitly called `CLEAR_WEATHER_TYPE_PERSIST` mid-transition.
#[inline]
fn should_preserve_overtime_as_persist(
    on_mission: u8,
    active_presets: u32,
    rel_pending: u8,
    pers_before: u8,
    over_type: i32,
    is_scripted_only: bool,
    explicitly_cleared: bool,
) -> bool {
    rel_pending == 0
        && pers_before == 0
        && over_type >= 0
        && !explicitly_cleared
        && (is_mission_or_preset_active(on_mission, active_presets) || is_scripted_only)
}

/// Whether Fix 2b may force a dynamic fallback after `handoff_to_dynamic(type_idx, 0)`
/// left `force_type_idx` set. Blocked while a mission, atmosphere preset, or
/// scripted-only non-seasonal weather is active so we never start a 45 s sunny
/// overtime on top of scripted mission/preset weather.
#[inline]
fn should_fallback_unmapped_handoff(
    allow_fallback: u8,
    force: i32,
    over: i32,
    on_mission: u8,
    active_presets: u32,
    is_scripted_only: bool,
) -> bool {
    allow_fallback == 0
        && force >= 0
        && over == -1
        && !is_mission_or_preset_active(on_mission, active_presets)
        && !is_scripted_only
}

/// Whether Fix 5 (`_RESET_WEATHER_OVERRIDES`) may clear residual lock/freeze state.
#[inline]
fn should_reset_overrides_run(on_mission: u8, active_presets: u32) -> bool {
    !is_mission_or_preset_active(on_mission, active_presets)
}

/// Whether Fix 6 may switch the active weather cycle/subseason to `story_min_rank`.
/// Skips special non-seasonal cycle sets (`cur_ci >= 4`), explicit weather overrides,
/// missions, atmosphere presets, and active locks/transitions.
#[inline]
#[allow(clippy::too_many_arguments)]
fn should_sync_season(
    cur_ci: u32,
    override_type: i32,
    on_mission: u8,
    active_presets: u32,
    force_type: i32,
    frozen: u8,
    over_type: i32,
    script_trans_active: bool,
) -> bool {
    cur_ci < 4
        && override_type < 0
        && !is_mission_or_preset_active(on_mission, active_presets)
        && force_type < 0
        && frozen == 0
        && over_type == -1
        && !script_trans_active
}

/// Free-roam orphaned-lock watchdog policy (Fix 7). Returns `Some((grace_sec, reason))`
/// when the watchdog should accumulate time toward releasing a stuck lock, or `None`
/// when the current weather state is legitimately owned (mission, preset, special
/// cycle `cur_ci >= 4`, release/transition in flight, or scripted-only non-seasonal
/// weather without a recent mission/preset end).
#[inline]
#[allow(clippy::too_many_arguments)]
fn watchdog_policy(
    cur_ci: u32,
    on_mission: u8,
    active_presets: u32,
    release_in_flight: bool,
    script_trans_active: bool,
    force_type: i32,
    frozen: u8,
    is_scripted_only_lock: bool,
    recent_mission: bool,
    recent_save: bool,
) -> Option<(f32, &'static str)> {
    let has_lock = force_type >= 0 || frozen != 0;
    if !has_lock
        || cur_ci >= 4
        || is_mission_or_preset_active(on_mission, active_presets)
        || release_in_flight
        || script_trans_active
    {
        return None;
    }
    if is_scripted_only_lock && !recent_mission {
        return None;
    }
    if recent_mission {
        Some((POST_MISSION_GRACE_SEC, "post-mission grace elapsed"))
    } else if recent_save {
        Some((POST_SAVE_GRACE_SEC, "post-save grace elapsed"))
    } else {
        Some((FREEROAM_TIMEOUT_SEC, "free-roam timeout elapsed"))
    }
}

#[path = "../weather_transitions.rs"]
mod transitions;
pub(crate) use transitions::*;

pub(crate) unsafe fn apply_warp_weather(
    base: usize,
    weather: Weather,
    capture: &crate::spawn_spot::warp::WeatherCapture,
    type_count: usize,
) -> Result<(), String> {
    let t = At { w: weather, base, globe_model: false };
    let g = &weather.globals;
    let indices = [capture.force_type_idx, capture.override_type_idx, capture.script_trans_prev, capture.script_trans_next];
    if indices.into_iter().flatten().any(|index| index < -1 || (index >= 0 && index as usize >= type_count))
        || capture.transition_frac.is_some_and(|fraction| !(0.0..=1.0).contains(&fraction))
    {
        return Err("captured weather indices or transition are unavailable".into());
    }
    unsafe {
        let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
        if sets.is_null() || capture.active_cycle_idx >= usize::from(get::<u16>(t.g(g.weather_set_count))) {
            return Err("captured weather cycle is unavailable".into());
        }
        let set = *sets.add(capture.active_cycle_idx);
        if set.cycles.is_null() || capture.active_season_idx >= usize::from(set.count) {
            return Err("captured weather season is unavailable".into());
        }
        let cycle = *set.cycles.add(capture.active_season_idx);
        t.lock_weather_mutex();
        t.set_weather_cycle_season(set.hash, cycle.hash);
        t.unlock_weather_mutex();

        t.lock_mutex();
        // A captured transition belongs to the warp even if its endpoints match our fade.
        transitions::cancel_fade(&t);
        for (rva, value) in [
            (g.force_type_idx, capture.force_type_idx), (g.override_type_idx, capture.override_type_idx),
            (g.script_trans_prev, capture.script_trans_prev), (g.script_trans_next, capture.script_trans_next),
        ] {
            if let Some(value) = value {
                put::<i32>(t.g(rva), value);
            }
        }
        if let Some(fraction) = capture.transition_frac {
            put::<f32>(t.g(g.transition_frac), fraction);
        }
        if let Some(freeze) = capture.freeze_weather {
            put::<u8>(t.g(g.freeze_weather), u8::from(freeze));
        }
        t.unlock_mutex();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Installation
// ---------------------------------------------------------------------------

/// Whether `LARP_WEATHER_FIX` (or `LARP_WEATHER`) enables the seasonal dynamic weather fix.
/// Enabled by default; `0`, `off`, or `false` disables it.
fn parse_enabled(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"),
    }
}

pub(crate) fn env_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let legacy = std::env::var("LARP_WEATHER").ok();
        let fix = std::env::var("LARP_WEATHER_FIX").ok();
        parse_enabled(fix.as_deref()) && parse_enabled(legacy.as_deref())
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_clock_tracks_hour_buttons_and_real_dates_both_ways() {
        for advance_date in [false, true] {
            let mut clock = super::WindowClock::default();
            let start = super::DateTime {
                year: 2026, month: 11, day: 10, hour: 23, ..Default::default()
            };
            let base = super::window_night(&start);
            for t in (23..=191).chain((0..191).rev()) {
                let c = super::DateTime {
                    day: start.day + if advance_date { t / 24 } else { 0 },
                    hour: t % 24, ..start
                };
                let result = clock.sample(&c);
                assert_eq!(result & 0x00ff_ffff, base + ((t + 12) / 24) as u32 - 1);
                assert_eq!(result >> 24, super::window_state(&c) >> 24);
                assert_eq!(clock.sample(&c), result);
            }
        }
    }

    #[test]
    fn distant_rooms_fade_without_reseeding() {
        let state = |hour| super::window_state(&super::DateTime {
            year: 2026, month: 11, day: 31, hour, ..Default::default()
        });
        assert_eq!(state(12) >> 24, 0);
        assert_eq!(state(5) >> 24, 255);
        assert_eq!(state(7) >> 24, 0);
        assert_eq!(state(17) >> 24, 0);
        assert_eq!(state(19) >> 24, 255);
        assert_eq!(state(18) >> 24, 128);
        assert_eq!(state(6) >> 24, 128);
        assert_eq!(state(18) & 0x00ff_ffff, state(23) & 0x00ff_ffff);
    }

    #[test]
    fn night_windows_follow_the_evening_date() {
        let night = |year, month, day, hour| super::window_night(&super::DateTime {
            year, month, day, hour, ..Default::default()
        });
        for ((y, m, d), (ny, nm, nd)) in [
            ((2025, 11, 31), (2026, 0, 1)),
            ((2024, 1, 28), (2024, 1, 29)),
            ((2024, 1, 29), (2024, 2, 1)),
            ((2100, 1, 28), (2100, 2, 1)),
            ((2000, 1, 29), (2000, 2, 1)),
            ((2026, 3, 30), (2026, 4, 1)),
            ((2026, 5, 14), (2026, 5, 15)),
        ] {
            let evening = night(y, m, d, 23);
            assert_eq!(evening, night(ny, nm, nd, 0));
            assert_eq!(evening, night(ny, nm, nd, 11));
            assert_eq!(evening + 1, night(ny, nm, nd, 12));
            assert_eq!(evening + 1, night(ny, nm, nd, 23));
        }
    }

    use super::{
        FREEROAM_TIMEOUT_SEC, MAX_SUBSEASONS, MAX_WEATHER_TYPES, POST_MISSION_GRACE_SEC, POST_SAVE_GRACE_SEC, RuntimeSeasonMap, overtime_will_complete, parse_enabled, should_fallback_unmapped_handoff,
        should_preserve_overtime_as_persist, should_reset_overrides_run, should_sync_season,
        watchdog_policy,
    };

    /// Weather fixes default ON when unset; explicit 0/off/false/no disables them.
    #[test]
    fn weather_fix_defaults_on_and_allows_opt_out() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("")));
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some(" 1 ")));
        assert!(parse_enabled(Some("true")));
        assert!(parse_enabled(Some("classic")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("OFF")));
        assert!(!parse_enabled(Some("false")));
    }

    /// Scripted hurricane/mission overtime transitions started with `bPersist=0`
    /// must be promoted back to persistent on completion unless explicitly cleared.
    #[test]
    fn hurricane_and_mission_overtime_preserved_unless_explicitly_cleared() {
        // Active mission with bPersist=0 (Fix 1) preserves even seasonal weather.
        assert!(should_preserve_overtime_as_persist(1, 0, 0, 0, 12, false, false));
        // Active atmosphere preset preserves hurricane weather even if on_mission == 0.
        assert!(should_preserve_overtime_as_persist(0, 1, 0, 0, 42, true, false));
        // Scripted-only non-seasonal weather (e.g. hurricane) is preserved even outside mission flag.
        assert!(should_preserve_overtime_as_persist(0, 0, 0, 0, 42, true, false));
        // Explicit CLEAR_WEATHER_TYPE_PERSIST mid-overtime always wins.
        assert!(!should_preserve_overtime_as_persist(1, 1, 0, 0, 42, true, true));
        // Release Stage-2 transitions (`rel_pending == 1`) or already-persistent transitions stay untouched.
        assert!(!should_preserve_overtime_as_persist(1, 0, 1, 0, 42, true, false));
        assert!(!should_preserve_overtime_as_persist(1, 0, 0, 1, 42, true, false));
        // Normal free-roam seasonal overtime with bPersist=0 is NOT forced persistent.
        assert!(!should_preserve_overtime_as_persist(0, 0, 0, 0, 5, false, false));
    }

    #[test]
    fn overtime_completion_matches_title_threshold() {
        assert!(!overtime_will_complete(1000.0, 5000.0, 0.016));
        assert!(overtime_will_complete(16.0, 5000.0, 0.016));
        assert!(overtime_will_complete(10.0, 5000.0, 0.016));
        assert!(overtime_will_complete(0.0, 1.0, 0.0));
    }

    /// Unmapped `handoff_to_dynamic(type_idx, 0)` (called by Atmosphere Preset Manager
    /// before applying a preset) must never spawn a rogue 45 s sunny overtime during
    /// missions, presets, or scripted-only hurricane weather.
    #[test]
    fn handoff_fallback_respects_missions_presets_and_scripted_weather() {
        assert!(should_fallback_unmapped_handoff(0, 7, -1, 0, 0, false));
        assert!(!should_fallback_unmapped_handoff(0, 7, -1, 1, 0, false));
        assert!(!should_fallback_unmapped_handoff(0, 7, -1, 0, 2, false));
        assert!(!should_fallback_unmapped_handoff(0, 42, -1, 0, 0, true));
        assert!(!should_fallback_unmapped_handoff(1, 7, -1, 0, 0, false));
        assert!(!should_fallback_unmapped_handoff(0, -1, -1, 0, 0, false));
        assert!(!should_fallback_unmapped_handoff(0, 7, 3, 0, 0, false));
    }

    /// `_RESET_WEATHER_OVERRIDES` (Fix 5) skips clearing during active missions or presets.
    #[test]
    fn reset_overrides_skips_active_mission_or_preset() {
        assert!(should_reset_overrides_run(0, 0));
        assert!(!should_reset_overrides_run(1, 0));
        assert!(!should_reset_overrides_run(0, 1));
    }

    /// Season sync (Fix 6) skips special non-seasonal cycle sets (`cur_ci >= 4`) and
    /// explicit weather overrides (`override_type >= 0`).
    #[test]
    fn season_sync_guards_special_cycles_and_overrides() {
        assert!(should_sync_season(1, -1, 0, 0, -1, 0, -1, false));
        assert!(!should_sync_season(4, -1, 0, 0, -1, 0, -1, false));
        assert!(!should_sync_season(1, 15, 0, 0, -1, 0, -1, false));
        assert!(!should_sync_season(1, -1, 1, 0, -1, 0, -1, false));
        assert!(!should_sync_season(1, -1, 0, 1, -1, 0, -1, false));
        assert!(!should_sync_season(1, -1, 0, 0, 3, 0, -1, false));
        assert!(!should_sync_season(1, -1, 0, 0, -1, 1, -1, false));
        assert!(!should_sync_season(1, -1, 0, 0, -1, 0, 4, false));
        assert!(!should_sync_season(1, -1, 0, 0, -1, 0, -1, true));
    }

    /// Watchdog (Fix 7) protects hurricane/scripted-only weather and special cycles,
    /// while still releasing orphaned seasonal locks or post-mission leftovers.
    #[test]
    fn watchdog_protects_scripted_hurricane_but_releases_orphans() {
        // Active mission, preset, or special cycle >= 4: never release.
        assert_eq!(watchdog_policy(1, 1, 0, false, false, 42, 0, true, false, false), None);
        assert_eq!(watchdog_policy(1, 0, 1, false, false, 42, 0, true, false, false), None);
        assert_eq!(watchdog_policy(4, 0, 0, false, false, 42, 0, true, true, false), None);
        // Scripted-only hurricane in free roam without a recent mission end: protected.
        assert_eq!(watchdog_policy(1, 0, 0, false, false, 42, 0, true, false, false), None);
        assert_eq!(watchdog_policy(1, 0, 0, false, false, 42, 0, true, false, true), None);
        // Scripted-only lock left behind right after a mission/preset ended: 15 s grace.
        assert_eq!(
            watchdog_policy(1, 0, 0, false, false, 42, 0, true, true, false),
            Some((POST_MISSION_GRACE_SEC, "post-mission grace elapsed"))
        );
        // Seasonal orphaned lock in free roam / after save: normal timers apply.
        assert_eq!(
            watchdog_policy(1, 0, 0, false, false, 5, 0, false, false, true),
            Some((POST_SAVE_GRACE_SEC, "post-save grace elapsed"))
        );
        assert_eq!(
            watchdog_policy(1, 0, 0, false, false, 5, 0, false, false, false),
            Some((FREEROAM_TIMEOUT_SEC, "free-roam timeout elapsed"))
        );
    }

    #[test]
    fn season_map_distinguishes_seasonal_and_scripted_only_weather() {
        let mut map = RuntimeSeasonMap {
            b_to_a: [-1; MAX_WEATHER_TYPES],
            a_to_b: [[-1; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
            in_schedule: [false; MAX_WEATHER_TYPES],
            any_populated: false,
        };
        // Unpopulated map never falsely flags weather as scripted-only.
        assert!(!map.is_scripted_only_weather(42));
        map.in_schedule[3] = true;
        map.any_populated = true;
        assert!(!map.is_scripted_only_weather(3));
        assert!(map.is_scripted_only_weather(42));
        assert!(!map.is_scripted_only_weather(-1));
        assert!(!map.is_scripted_only_weather(MAX_WEATHER_TYPES as i32));
    }
}
