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
//! One weather choice, `LARP_WEATHER=off|fix|varied` ([`choice`]): `off` is
//! the game's own weather, which follows the story chapters, and nothing here
//! or in `larp_weather` is installed; `fix` is these fixes; `varied` is the
//! built-in varied weather (`larp_weather`, ported from Beer 0.13.0). Never
//! both: they drive the same weather and would fight. Unset or empty,
//! `LARP_WEATHER_FIX` decides as it always did.
//!
//! The fixes are installed only when chosen and this build has a weather hook
//! table (`larp_game::hooks::Hooks::weather`). They are not installed, and no
//! state of theirs is armed, otherwise.
//! Schedule handoffs fade by default (Tequila ae7d99a5, GPL-3.0-or-later).
//! Set `LARP_WEATHER_SMOOTH=0` to retain the original handoffs.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_game::hooks::{Function, Weather};

const MAX_WEATHER_TYPES: usize = 256;
const MAX_SUBSEASONS: usize = 8;

const POST_MISSION_GRACE_SEC: f32 = 15.0;
const POST_SAVE_GRACE_SEC: f32 = 30.0;
const FREEROAM_TIMEOUT_SEC: f32 = 120.0;
const RECENT_WINDOW: Duration = Duration::from_secs(600);
const CLOCK_RUNNING_WINDOW: Duration = Duration::from_secs(5);

struct At {
    w: Weather,
    base: usize,
    globe_model: bool,
}

static AT: OnceLock<At> = OnceLock::new();

pub fn installed() -> bool {
    AT.get().is_some()
}

fn at() -> &'static At {
    AT.get().expect("weather hooks installed before title runs")
}

// Original trampolines populated by `larp_loader::detour`.
static ORIG_CLEAR_WEATHER_PERSIST: AtomicUsize = AtomicUsize::new(0);
static ORIG_RESET_WEATHER_OVERRIDES: AtomicUsize = AtomicUsize::new(0);
static ORIG_FIND_WEATHER_IN_SEASON: AtomicUsize = AtomicUsize::new(0);
static ORIG_HANDOFF_TO_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
static ORIG_EVAL_OFFSET_HOURS: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_PREV_DAY_PATTERN: AtomicUsize = AtomicUsize::new(0);
static ORIG_UPDATE_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
static ORIG_UPDATE_OVERTIME: AtomicUsize = AtomicUsize::new(0);
static ORIG_WEATHER_CLOCK_SAVE: AtomicUsize = AtomicUsize::new(0);
static ORIG_WEATHER_CLOCK_LOAD: AtomicUsize = AtomicUsize::new(0);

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
struct SeasonDayState {
    cycle_idx: u32,
    season_idx: u32,
    day_idx: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WeatherEvalOut {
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

#[path = "globes.rs"]
mod globes;

impl At {
    // 1.0.2.1 model lookup used by IS_MODEL_VALID. Run on the game thread
    // before streaming builds the post and its light child. The registry can
    // unload/rebind a model, so never retain a guest pointer between ticks.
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
                && get::<u32>(model + 0x48) == 0x409a_e3fc // globe bounds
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

// Noon-to-noon calendar index. Before noon use the previous civil day, including
// on 1 January and across leap days. The title uses zero-based months.
fn window_night(c: &DateTime) -> u32 {
    const START: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let y = c.year - 1;
    let leap = c.year % 4 == 0 && (c.year % 100 != 0 || c.year % 400 == 0);
    let date = 365 * y + y / 4 - y / 100 + y / 400 + START[c.month as usize]
        + i32::from(leap && c.month >= 2) + c.day;
    (date - i32::from(c.hour < 12)) as u32
}

// Carry the blend and the date in one atomic word, so a draw cannot see a
// new date with the previous evening's blend. Use native distant colours by day.
fn window_state(c: &DateTime) -> u32 {
    let hours_from_noon = (time_of_day_fraction(c) * 24.0 - 12.0).abs();
    let t = ((hours_from_noon - 5.0) / 2.0).clamp(0.0, 1.0);
    let fade = (t * t * (3.0 - 2.0 * t) * 255.0).round() as u32;
    window_night(c) | (fade << 24)
}

// VISE's hour buttons can wrap the time without advancing the calendar.
// Count only those missing midnights. A real date rollover already contributes
// one day. Going backwards must recover the same night, including after 00:00.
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
                // A calendar seek or new save supersedes time-only stepping.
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

#[path = "weather_transitions.rs"]
mod transitions;
use transitions::*;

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

/// The weather choice (`LARP_WEATHER`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    /// The game's own weather, untouched.
    Off,
    /// The dynamic weather and season fixes of this module.
    Fix,
    /// The built-in varied weather (`larp_weather`).
    Varied,
}

/// The choice `LARP_WEATHER` (`weather`) makes, any case: `off` (or `0`,
/// `false`, `no`), `fix` or `varied` decide on their own. Unset or empty, and
/// the older `on` / `1` / `true` / `yes`, leave it to `LARP_WEATHER_FIX`
/// (`fix`) as before: [`parse_enabled`] picks `fix`, else `off`. Any other
/// value is read as `on`, with the reason.
fn choice(weather: Option<&str>, fix: Option<&str>) -> (Choice, Option<String>) {
    let legacy = || if parse_enabled(fix) { Choice::Fix } else { Choice::Off };
    let Some(w) = weather.map(str::trim).filter(|w| !w.is_empty()) else {
        return (legacy(), None);
    };
    match w.to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "no" => (Choice::Off, None),
        "fix" => (Choice::Fix, None),
        "varied" => (Choice::Varied, None),
        "on" | "1" | "true" | "yes" => (legacy(), None),
        _ => (legacy(), Some(format!("LARP_WEATHER={w} is not off, fix or varied: read as on"))),
    }
}

/// `LARP_WEATHER_VARIANCE`: `low`, `medium`, `high` (unset: the default) or
/// `extreme`. Anything else is `high`, with the reason.
fn variance(value: Option<&str>) -> (larp_weather::Variance, Option<String>) {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return (larp_weather::Variance::High, None);
    };
    match larp_weather::Variance::parse(v) {
        Some(x) => (x, None),
        None => (
            larp_weather::Variance::High,
            Some(format!("LARP_WEATHER_VARIANCE={v} is not low, medium, high or extreme: high")),
        ),
    }
}

/// Installs what `LARP_WEATHER` asks for in the mapped image at `base`: the
/// fixes ([`install_fix`]), the varied weather ([`install_varied`]) or
/// nothing. Call before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    let env = |k: &str| std::env::var(k).ok();
    let (chosen, why) = choice(env("LARP_WEATHER").as_deref(), env("LARP_WEATHER_FIX").as_deref());
    if let Some(why) = why {
        tracing::warn!("weather: {why}");
    }
    match chosen {
        Choice::Off => tracing::info!("weather: the game's own weather (LARP_WEATHER=off / LARP_WEATHER_FIX=0)"),
        Choice::Fix => install_fix(blake3_hex, base),
        Choice::Varied => install_varied(base),
    }
}

/// Starts the built-in varied weather (`larp_weather`) on the image at `base`,
/// its variance from `LARP_WEATHER_VARIANCE`, everything else its defaults.
fn install_varied(base: usize) {
    let env = |k: &str| std::env::var(k).ok();
    let (variance, why) = variance(env("LARP_WEATHER_VARIANCE").as_deref());
    if let Some(why) = why {
        tracing::warn!("weather: {why}");
    }
    let settings = larp_weather::Settings {
        variance,
        #[cfg(feature = "diagnostics")]
        dev: larp_weather::Dev::parse(env("LARP_WEATHER_DEV").as_deref(), env("LARP_WEATHER_FORCE").as_deref()),
        ..larp_weather::Settings::default()
    };
    match larp_weather::start(base, settings) {
        Ok(()) => tracing::info!("weather: varied weather on, variance {}", variance.name()),
        Err(e) => tracing::warn!("weather: varied weather left off: {}; the game's own weather", e.0),
    }
}

/// Atomically places the 1 byte patch + 10 detours; if ANY site fails to patch
/// or detour, rolls back every previously placed site and clears its original
/// trampoline pointer so the title is never left half-patched (review fix on
/// upstream PR #3715).
fn install_all_atomic<FPatch, FDetour, FRestore>(
    w: Weather,
    base: usize,
    detours: &[(&str, Function, usize, &AtomicUsize); 10],
    mut apply_patch: FPatch,
    mut apply_detour: FDetour,
    mut restore_bytes: FRestore,
) -> Result<usize, String>
where
    FPatch: FnMut(usize, &[u8], &[u8]) -> Result<(), String>,
    FDetour: FnMut(usize, &[u8], &[usize], usize, &AtomicUsize) -> Result<(), String>,
    FRestore: FnMut(usize, &[u8]),
{
    // Fix 1: 3-byte surgical patch (`mov r8b, 1` -> `mov r8b, bl`).
    let p = w.overtime_persist_patch;
    apply_patch(base + p.rva, p.old, p.new)
        .map_err(|e| format!("overtime persist patch at title+{:#x} failed: {e}", p.rva))?;

    let mut placed_detours: Vec<(usize, &'static [u8], &AtomicUsize)> = Vec::with_capacity(detours.len());
    for &(name, f, hook, original) in detours {
        if let Err(e) = apply_detour(base + f.rva, f.entry, f.rip_relative, hook, original) {
            // Roll back in reverse order so the mapped image is restored verbatim.
            for (addr, orig_bytes, orig_tramp) in placed_detours.into_iter().rev() {
                restore_bytes(addr, orig_bytes);
                orig_tramp.store(0, Ordering::Release);
            }
            restore_bytes(base + p.rva, p.old);
            return Err(format!("{name} at title+{:#x} not detoured: {e}; rolled back all weather hooks", f.rva));
        }
        placed_detours.push((base + f.rva, f.entry, original));
    }

    Ok(1 + placed_detours.len())
}

/// Restores original instructions over a patched/detoured site during rollback.
unsafe fn restore_code_bytes(target: usize, orig: &[u8]) {
    let mut current = vec![0u8; orig.len()];
    // SAFETY: mapped code verified readable at `target`; reading current bytes
    // lets `larp_loader::patch` restore `orig` through `VirtualProtect` + `FlushInstructionCache`.
    unsafe { core::ptr::copy_nonoverlapping(target as *const u8, current.as_mut_ptr(), orig.len()) };
    if current != orig {
        if let Err(e) = unsafe { larp_loader::patch(target, &current, orig) } {
            tracing::error!("weather: rollback at {target:#x} failed: {e}");
        }
    }
}

/// Installs the dynamic weather and season fixes in the mapped image at `base`
/// if this build has a weather hook table (`larp_game::hooks::Hooks::weather`).
/// Call before the title runs.
fn install_fix(blake3_hex: &str, base: usize) {
    let Some(w) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.weather) else {
        tracing::debug!("weather: no hook table for this build");
        return;
    };

    // Nothing is placed unless every one of the eleven sites is this build's
    // shape. A partial install leaves the title half-patched, and the fixes
    // that arm state (the season sync, whose `PENDING_SEASON_SYNC` starts set,
    // and the watchdog) would then drive a schedule the missing site was
    // supposed to feed.
    let expected: [(&str, usize, &[u8]); 11] = [
        ("overtime_persist_patch", w.overtime_persist_patch.rva, w.overtime_persist_patch.old),
        ("clear_weather_persist", w.clear_weather_persist.rva, w.clear_weather_persist.entry),
        ("reset_weather_overrides", w.reset_weather_overrides.rva, w.reset_weather_overrides.entry),
        ("find_weather_in_season", w.find_weather_in_season.rva, w.find_weather_in_season.entry),
        ("handoff_to_dynamic", w.handoff_to_dynamic.rva, w.handoff_to_dynamic.entry),
        ("eval_offset_hours", w.eval_offset_hours.rva, w.eval_offset_hours.entry),
        ("get_prev_day_pattern", w.get_prev_day_pattern.rva, w.get_prev_day_pattern.entry),
        ("update_dynamic", w.update_dynamic.rva, w.update_dynamic.entry),
        ("update_overtime", w.update_overtime.rva, w.update_overtime.entry),
        ("weather_clock_save", w.weather_clock_save.rva, w.weather_clock_save.entry),
        ("weather_clock_load", w.weather_clock_load.rva, w.weather_clock_load.entry),
    ];
    for (name, rva, want) in expected {
        // SAFETY: the table is for this exact image (its BLAKE3 hash), mapped
        // at `base`, and no title code runs yet.
        let got = unsafe { core::slice::from_raw_parts((base + rva) as *const u8, want.len()) };
        if got != want {
            tracing::warn!(
                "weather: title+{rva:#x} ({name}) is not the shape this table has for this build; \
                 the weather fix is left out"
            );
            return;
        }
    }

    let detours: [(&str, Function, usize, &AtomicUsize); 10] = [
        (
            "clear_weather_persist",
            w.clear_weather_persist,
            hook_clear_weather_persist as *const () as usize,
            &ORIG_CLEAR_WEATHER_PERSIST,
        ),
        (
            "reset_weather_overrides",
            w.reset_weather_overrides,
            hook_reset_weather_overrides as *const () as usize,
            &ORIG_RESET_WEATHER_OVERRIDES,
        ),
        (
            "find_weather_in_season",
            w.find_weather_in_season,
            hook_find_weather_in_season as *const () as usize,
            &ORIG_FIND_WEATHER_IN_SEASON,
        ),
        (
            "handoff_to_dynamic",
            w.handoff_to_dynamic,
            hook_handoff_to_dynamic as *const () as usize,
            &ORIG_HANDOFF_TO_DYNAMIC,
        ),
        (
            "eval_offset_hours",
            w.eval_offset_hours,
            hook_eval_offset_hours as *const () as usize,
            &ORIG_EVAL_OFFSET_HOURS,
        ),
        (
            "get_prev_day_pattern",
            w.get_prev_day_pattern,
            hook_get_prev_day_pattern as *const () as usize,
            &ORIG_GET_PREV_DAY_PATTERN,
        ),
        (
            "update_dynamic",
            w.update_dynamic,
            hook_update_dynamic as *const () as usize,
            &ORIG_UPDATE_DYNAMIC,
        ),
        (
            "update_overtime",
            w.update_overtime,
            hook_update_overtime as *const () as usize,
            &ORIG_UPDATE_OVERTIME,
        ),
        (
            "weather_clock_save",
            w.weather_clock_save,
            hook_weather_clock_save as *const () as usize,
            &ORIG_WEATHER_CLOCK_SAVE,
        ),
        (
            "weather_clock_load",
            w.weather_clock_load,
            hook_weather_clock_load as *const () as usize,
            &ORIG_WEATHER_CLOCK_LOAD,
        ),
    ];

    match install_all_atomic(
        w,
        base,
        &detours,
        // SAFETY: all 11 sites were verified above before any title thread runs.
        |addr, old, new| unsafe { larp_loader::patch(addr, old, new) }.map_err(|e| e.to_string()),
        |addr, entry, rip_rel, hook, orig| {
            unsafe { larp_loader::detour(addr, entry, rip_rel, hook, orig) }.map_err(|e| e.to_string())
        },
        |addr, orig| unsafe { restore_code_bytes(addr, orig) },
    ) {
        Ok(placed) => {
            // Publish `AT` ONLY after all 11 hooks succeed atomically.
            let globe_model = blake3_hex.eq_ignore_ascii_case(
                "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
            );
            let _ = AT.set(At { w, base, globe_model });
            tracing::info!("weather: dynamic weather & season fixes installed ({placed}/11 hooks)");
        }
        Err(why) => {
            tracing::warn!("weather: {why}; weather fix left disabled");
        }
    }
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
        AT, AtomicUsize, FREEROAM_TIMEOUT_SEC, MAX_SUBSEASONS, MAX_WEATHER_TYPES, Ordering,
        POST_MISSION_GRACE_SEC, POST_SAVE_GRACE_SEC, RuntimeSeasonMap, install_all_atomic,
        Choice, choice, overtime_will_complete, parse_enabled, should_fallback_unmapped_handoff,
        should_preserve_overtime_as_persist, should_reset_overrides_run, should_sync_season,
        variance, watchdog_policy,
    };

    /// The build the weather's table is for.
    const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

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

    /// Unset, `LARP_WEATHER_FIX` decides as before; `off`, `fix` and `varied`
    /// decide on their own and never name both; the older `on` still defers to
    /// `LARP_WEATHER_FIX`.
    #[test]
    fn one_weather_choice_keeps_the_fix_default() {
        assert_eq!(choice(None, None), (Choice::Fix, None));
        assert_eq!(choice(Some(""), None), (Choice::Fix, None));
        assert_eq!(choice(Some(" "), Some("1")), (Choice::Fix, None));
        assert_eq!(choice(None, Some("0")), (Choice::Off, None));
        assert_eq!(choice(None, Some("off")), (Choice::Off, None));
        assert_eq!(choice(Some("on"), None), (Choice::Fix, None));
        assert_eq!(choice(Some("ON"), Some("0")), (Choice::Off, None));
        assert_eq!(choice(Some("1"), Some("1")), (Choice::Fix, None));
        assert_eq!(choice(Some("off"), None), (Choice::Off, None));
        assert_eq!(choice(Some("off"), Some("1")), (Choice::Off, None));
        assert_eq!(choice(Some("0"), None), (Choice::Off, None));
        assert_eq!(choice(Some("false"), Some("1")), (Choice::Off, None));
        assert_eq!(choice(Some("no"), None), (Choice::Off, None));
        assert_eq!(choice(Some("fix"), None), (Choice::Fix, None));
        assert_eq!(choice(Some("Fix"), Some("0")), (Choice::Fix, None));
        assert_eq!(choice(Some("varied"), None), (Choice::Varied, None));
        assert_eq!(choice(Some(" VARIED "), Some("1")), (Choice::Varied, None));
        assert_eq!(choice(Some("varied"), Some("0")), (Choice::Varied, None));
        let (c, why) = choice(Some("sunny"), None);
        assert_eq!(c, Choice::Fix);
        assert!(why.is_some());
        let (c, why) = choice(Some("sunny"), Some("0"));
        assert_eq!(c, Choice::Off);
        assert!(why.is_some());
    }

    #[test]
    fn variance_defaults_to_high() {
        use larp_weather::Variance;
        assert_eq!(variance(None), (Variance::High, None));
        assert_eq!(variance(Some("")), (Variance::High, None));
        assert_eq!(variance(Some("low")), (Variance::Low, None));
        assert_eq!(variance(Some("MEDIUM")), (Variance::Medium, None));
        assert_eq!(variance(Some(" high ")), (Variance::High, None));
        assert_eq!(variance(Some("extreme")), (Variance::Extreme, None));
        let (v, why) = variance(Some("wild"));
        assert_eq!(v, Variance::High);
        assert!(why.is_some());
    }

    /// If any detour fails mid-install, every previously placed patch/detour
    /// must be rolled back verbatim, every trampoline pointer cleared, and `AT`
    /// left unset.
    #[test]
    fn partial_detour_failure_rolls_back_all_sites_and_leaves_at_unset() {
        let w = larp_game::hooks::hooks(BUILD)
            .and_then(|h| h.weather)
            .expect("weather hook table");
        let origs: [AtomicUsize; 10] = std::array::from_fn(|_| AtomicUsize::new(0));
        let detours = [
            ("clear_weather_persist", w.clear_weather_persist, 1, &origs[0]),
            ("reset_weather_overrides", w.reset_weather_overrides, 2, &origs[1]),
            ("find_weather_in_season", w.find_weather_in_season, 3, &origs[2]),
            ("handoff_to_dynamic", w.handoff_to_dynamic, 4, &origs[3]),
            ("eval_offset_hours", w.eval_offset_hours, 5, &origs[4]),
            ("get_prev_day_pattern", w.get_prev_day_pattern, 6, &origs[5]),
            ("update_dynamic", w.update_dynamic, 7, &origs[6]),
            ("update_overtime", w.update_overtime, 8, &origs[7]),
            ("weather_clock_save", w.weather_clock_save, 9, &origs[8]),
            ("weather_clock_load", w.weather_clock_load, 10, &origs[9]),
        ];

        let patched: std::cell::RefCell<std::collections::BTreeMap<usize, Vec<u8>>> =
            std::cell::RefCell::new(std::collections::BTreeMap::new());
        let mut detour_calls = 0usize;
        let result = install_all_atomic(
            w,
            0x1000_0000,
            &detours,
            |addr, _old, new| {
                patched.borrow_mut().insert(addr, new.to_vec());
                Ok(())
            },
            |addr, entry, _rip_rel, _hook, orig| {
                detour_calls += 1;
                if detour_calls == 4 {
                    return Err("injected failure on detour #4".to_owned());
                }
                patched.borrow_mut().insert(addr, vec![0xE9; entry.len()]);
                orig.store(0xDEAD_0000 + detour_calls, Ordering::Release);
                Ok(())
            },
            |addr, orig_bytes| {
                patched.borrow_mut().insert(addr, orig_bytes.to_vec());
            },
        );

        assert!(result.is_err(), "injected failure must fail installation");
        assert!(AT.get().is_none(), "AT must stay unset on failed install");
        let patched = patched.borrow();
        // Byte patch and detours #1..#3 must all have been restored to original bytes.
        assert_eq!(patched.get(&(0x1000_0000 + w.overtime_persist_patch.rva)).map(Vec::as_slice), Some(w.overtime_persist_patch.old));
        assert_eq!(patched.get(&(0x1000_0000 + w.clear_weather_persist.rva)).map(Vec::as_slice), Some(w.clear_weather_persist.entry));
        assert_eq!(patched.get(&(0x1000_0000 + w.reset_weather_overrides.rva)).map(Vec::as_slice), Some(w.reset_weather_overrides.entry));
        assert_eq!(patched.get(&(0x1000_0000 + w.find_weather_in_season.rva)).map(Vec::as_slice), Some(w.find_weather_in_season.entry));
        for orig in &origs {
            assert_eq!(orig.load(Ordering::Acquire), 0, "all trampoline pointers must be cleared on rollback");
        }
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
