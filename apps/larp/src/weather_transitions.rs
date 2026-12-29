//! Schedule handoffs adapted from Tequila's weather hooks (GPL-3.0-or-later).
//! Both installers supply the original functions and the build-specific weather table.
use super::*;
use std::sync::atomic::AtomicU64;

/// How long the weather takes back to the schedule: an hour of the game's clock.
const FADE_SEC: f32 = 120.0;
/// The largest part of the sky that may change in one frame when the schedule takes over.
const MAX_STEP: f32 = 0.05;
/// For how many updates after a release the schedule's first weather is waited for.
const RELEASE_TICKS: u32 = 120;

/// Updates left in which a step to the schedule's weather is one of ours, to be faded.
static RELEASED: AtomicU32 = AtomicU32::new(0);
/// The fade under way (`fade_id`), or `NO_FADE`.
static FADE: AtomicU64 = AtomicU64::new(NO_FADE);
const NO_FADE: u64 = u64::MAX;

/// Whether the weather fades where a fix gives it back to the schedule (`LARP_WEATHER_SMOOTH`).
fn smooth() -> bool {
    #[cfg(test)]
    if tests::sim::ABRUPT.with(std::cell::Cell::get) {
        return false;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_enabled(std::env::var("LARP_WEATHER_SMOOTH").ok().as_deref()))
}

/// The weather on screen below a timed change: one type, or a part of the way to the next.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Shown {
    prev: i32,
    next: i32,
    interp: f32,
}

impl Shown {
    fn only(type_idx: i32) -> Self {
        Self { prev: type_idx, next: type_idx, interp: 0.0 }
    }

    /// # Safety
    /// The title's weather globals must be mapped at `t`.
    unsafe fn read(t: &At) -> Self {
        let g = &t.w.globals;
        unsafe {
            let interp = get::<f32>(t.g(g.type_interp));
            Self {
                prev: get(t.g(g.prev_type_idx)),
                next: get(t.g(g.next_type_idx)),
                interp: if interp.is_finite() { interp.clamp(0.0, 1.0) } else { 0.0 },
            }
        }
    }

    /// # Safety
    /// As [`Shown::read`], on the title's weather thread.
    unsafe fn write(self, t: &At) {
        let g = &t.w.globals;
        unsafe {
            put(t.g(g.prev_type_idx), self.prev);
            put(t.g(g.next_type_idx), self.next);
            put(t.g(g.type_interp), self.interp);
        }
    }

    fn mostly(self) -> i32 {
        if self.interp >= 0.5 { self.next } else { self.prev }
    }

    /// How much of the sky is of this type, 0 to 1.
    fn part(self, type_idx: i32) -> f32 {
        let mut part = 0.0;
        if self.prev == type_idx {
            part += 1.0 - self.interp;
        }
        if self.next == type_idx {
            part += self.interp;
        }
        part
    }

    /// The largest change of any type's part from this to `to`.
    fn step(self, to: Self) -> f32 {
        [self.prev, self.next, to.prev, to.next]
            .into_iter()
            .map(|i| (self.part(i) - to.part(i)).abs())
            .fold(0.0, f32::max)
    }
}

/// A fade from what is on screen: it starts as `shown` looks and ends with `shown.next` alone.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Fade {
    shown: Shown,
    /// Whether it ends with the schedule's weather. Only two types can be on screen, so between two
    /// others the one under way is completed first and the schedule's comes after it.
    last: bool,
}

/// The way from `before` to the schedule's `after`, or `None` if the eye cannot tell them apart.
fn plan_fade(before: Shown, after: Shown) -> Option<Fade> {
    if before.step(after) <= MAX_STEP {
        return None;
    }
    let to = after.mostly();
    let turned = Shown { prev: before.next, next: before.prev, interp: 1.0 - before.interp };
    let single = before.prev == before.next || before.part(before.mostly()) >= 1.0 - MAX_STEP * 0.5;
    let (shown, last) = if single {
        (Shown { prev: before.mostly(), next: to, interp: 0.0 }, true)
    } else if to == before.next {
        (before, true)
    } else if to == before.prev {
        (turned, true)
    } else {
        (if before.mostly() == before.next { before } else { turned }, false)
    };
    Some(Fade { shown, last })
}

/// A fade as its two types and whether it is the last, to know it from a script's own.
fn fade_id(prev: i32, next: i32, last: bool) -> u64 {
    (u64::from(prev as u32 & 0xFFFF) << 32) | (u64::from(next as u32 & 0xFFFF) << 1) | u64::from(last)
}

/// The title's scripted transition, which [`fade`] borrows: it moves the weather on screen itself,
/// so clouds, light and rain go together, and then hands its last type to the schedule. How far it
/// is, its seconds in all and those gone (three f32) follow its two types.
const TRANS_INTERP: usize = 4;
const TRANS_SEC: usize = 8;
const TRANS_GONE: usize = 12;

/// # Safety
/// On the title's weather thread, with its globals mapped at `t`.
unsafe fn start_fade(t: &At, fade: Fade, sec: f32) {
    let g = &t.w.globals;
    let Fade { shown, last } = fade;
    let sec = if sec.is_finite() { sec.max(0.001) } else { FADE_SEC };
    unsafe {
        shown.write(t);
        put::<f32>(t.g(g.script_trans_next + TRANS_INTERP), shown.interp);
        put::<f32>(t.g(g.script_trans_next + TRANS_SEC), sec);
        put::<f32>(t.g(g.script_trans_next + TRANS_GONE), shown.interp * sec);
        put::<i32>(t.g(g.script_trans_prev), shown.prev);
        put::<i32>(t.g(g.script_trans_next), shown.next);
    }
    FADE.store(fade_id(shown.prev, shown.next, last), Ordering::Release);
}

/// Whether the transition under way is one of [`start_fade`]'s, and if so whether it is the last.
unsafe fn our_fade(t: &At) -> Option<bool> {
    let g = &t.w.globals;
    let (prev, next) = unsafe { (get::<i32>(t.g(g.script_trans_prev)), get::<i32>(t.g(g.script_trans_next))) };
    if prev < 0 || next < 0 {
        return None;
    }
    let fade = FADE.load(Ordering::Acquire);
    [true, false].into_iter().find(|&last| fade == fade_id(prev, next, last))
}

unsafe fn clear_transition(t: &At) {
    let g = &t.w.globals;
    unsafe {
        put::<i32>(t.g(g.script_trans_prev), -1);
        put::<i32>(t.g(g.script_trans_next), -1);
    }
}

unsafe fn is_type(t: &At, type_idx: i32) -> bool {
    let count = unsafe { get::<u32>(t.g(t.w.globals.type_count)) };
    u32::try_from(type_idx).is_ok_and(|i| i < count)
}

/// One of the fixes gave the weather back: if the schedule has another one, it is faded.
fn expect_schedule() {
    if smooth() {
        RELEASED.store(RELEASE_TICKS, Ordering::Release);
    }
}

/// Before the title's update: a fade that only completed what was on screen makes room for the
/// schedule. (The title ends the last one itself.)
unsafe fn before_schedule(t: &At) -> Shown {
    let g = &t.w.globals;
    unsafe {
        if our_fade(t) == Some(false) && get::<f32>(t.g(g.script_trans_next + TRANS_INTERP)) >= 1.0 {
            Shown::only(get(t.g(g.script_trans_next))).write(t);
            clear_transition(t);
            expect_schedule();
        }
        Shown::read(t)
    }
}

/// After the title's update: where the schedule took over with another weather than `before`, puts
/// that back and starts the fade.
unsafe fn after_schedule(t: &At, before: Shown) {
    let left = RELEASED.load(Ordering::Acquire);
    if left == 0 {
        return;
    }
    let g = &t.w.globals;
    unsafe {
        let held = get::<i32>(t.g(g.force_type_idx)) >= 0
            || get::<u8>(t.g(g.freeze_weather)) != 0
            || get::<i32>(t.g(g.override_type_idx)) >= 0
            || (get::<i32>(t.g(g.script_trans_prev)) != -1 && get::<i32>(t.g(g.script_trans_next)) != -1);
        if held {
            // A script has taken the weather meanwhile.
            RELEASED.store(0, Ordering::Release);
            return;
        }
        RELEASED.store(left - 1, Ordering::Release);
        let after = Shown::read(t);
        if ![before.prev, before.next, after.prev, after.next].into_iter().all(|i| is_type(t, i)) {
            return;
        }
        if let Some(fade) = plan_fade(before, after) {
            RELEASED.store(0, Ordering::Release);
            start_fade(t, fade, FADE_SEC);
            tracing::debug!("weather: fades from {before:?} to the schedule's {after:?} ({fade:?})");
        }
    }
}

/// Scans the active subseason's generic `arr_a` slots directly for `type_idx`.
unsafe fn find_in_season_array_a(t: &At, type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> bool {
    if type_idx < 0 || out_day_off.is_null() || out_time_off.is_null() || !unsafe { weather_tables_ready(t) } {
        return false;
    }
    let g = &t.w.globals;
    let ci = unsafe { get::<u32>(t.g(g.active_cycle_idx)) } as usize;
    let si = unsafe { get::<u32>(t.g(g.active_season_idx)) } as usize;
    let sets = unsafe { get::<*const SetEntry>(t.g(g.weather_sets_ptr)) };
    let pats = unsafe { get::<*const DayPattern>(t.g(g.day_patterns_ptr)) };
    let pat_count = usize::from(unsafe { get::<u16>(t.g(g.day_patterns_count)) });
    let cyc = unsafe { *(*sets.add(ci)).cycles.add(si) };
    let num_days = u32::from(cyc.count);
    if num_days == 0 {
        return false;
    }

    let clk = unsafe { get::<DateTime>(t.g(g.clock)) };
    if !clock_is_valid(&clk) {
        return false;
    }
    let raw_days = unsafe { t.days_since_year(&clk, 1970) }.max(0);
    let base_idx = (raw_days as u32) % num_days;
    let cur_frac = time_of_day_fraction(&clk);

    for d in 0..num_days {
        let idx = ((base_idx + d) % num_days) as usize;
        let pat_idx = unsafe { *cyc.days.add(idx) } as usize;
        if pat_idx >= pat_count {
            continue;
        }
        let pat = unsafe { *pats.add(pat_idx) };
        if pat.arr_a.is_null() || pat.cum_times.is_null() || pat.count_a == 0 || pat.count_t < pat.count_a {
            continue;
        }
        let mut found = false;
        let mut best_time = 0.0f32;
        let mut best_dist = 2.0f32;
        for j in 0..usize::from(pat.count_a) {
            if unsafe { *pat.arr_a.add(j) } as i32 == type_idx {
                let frac = unsafe { *pat.cum_times.add(j) };
                let dist = (frac - cur_frac).abs();
                if dist < best_dist {
                    best_dist = dist;
                    best_time = frac;
                    found = true;
                }
            }
        }
        if found {
            let mut diff = best_time - cur_frac;
            if diff.abs() < 0.01 {
                diff = 0.0;
            }
            unsafe {
                *out_day_off = d as i32;
                *out_time_off = diff;
            }
            return true;
        }
    }
    false
}

unsafe fn query_story_min_rank(t: &At) -> i32 {
    let g = &t.w.globals;
    let slots = unsafe { get::<u32>(t.g(g.story_cond_slots)) };
    let table = unsafe { get::<usize>(t.g(g.story_cond_table_ptr)) };
    if slots == 0 || table == 0 {
        return 0;
    }
    for &(cond_hash, ci, si) in &t.w.story_stages {
        if unsafe { t.condition_is_active(cond_hash) } {
            return (ci * 2 + si) as i32;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Detour implementations
// ---------------------------------------------------------------------------

/// Fix 2a: Season-suffix / runtime `DayPattern` lookup + non-negative `day_offset`.
pub(crate) extern "system" fn hook_find_weather_in_season(type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> u8 {
    find_weather_in_season(at(), type_idx, out_day_off, out_time_off)
}

fn find_weather_in_season(t: &At, type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> u8 {
    let orig: extern "system" fn(i32, *mut i32, *mut f32) -> u8 =
        unsafe { std::mem::transmute(ORIG_FIND_WEATHER_IN_SEASON.load(Ordering::Acquire)) };
    let mut ok = orig(type_idx, out_day_off, out_time_off);

    unsafe {
        if ok == 0 && weather_tables_ready(t) {
            let g = &t.w.globals;
            let ci = get::<u32>(t.g(g.active_cycle_idx)) as usize;
            let si = get::<u32>(t.g(g.active_season_idx)) as usize;
            let rank = ci * 2 + si;

            // 1. Direct scan of the active subseason's generic `arr_a` slots.
            if find_in_season_array_a(t, type_idx, out_day_off, out_time_off) {
                ok = 1;
                tracing::debug!("weather: matched type #{type_idx} via active subseason arr_a (cycle={ci}, sub={si})");
            }

            // 2. Runtime equivalence graph across loaded `DayPattern` tables.
            if ok == 0 && type_idx >= 0 && (type_idx as usize) < MAX_WEATHER_TYPES && rank < MAX_SUBSEASONS {
                let map = ensure_season_map(t);
                let mut candidate = i32::from(map.a_to_b[type_idx as usize][rank]);
                if candidate < 0 {
                    let canon = map.b_to_a[type_idx as usize];
                    if canon >= 0 && (canon as usize) < MAX_WEATHER_TYPES {
                        candidate = i32::from(map.a_to_b[canon as usize][rank]);
                        if candidate < 0 && find_in_season_array_a(t, i32::from(canon), out_day_off, out_time_off) {
                            ok = 1;
                            tracing::debug!(
                                "weather: remapped type #{type_idx} via canonical #{canon} in arr_a (cycle={ci}, sub={si})"
                            );
                        }
                    }
                }
                if ok == 0 && candidate >= 0 && candidate != type_idx {
                    ok = orig(candidate, out_day_off, out_time_off);
                    if ok != 0 {
                        tracing::debug!(
                            "weather: remapped type #{type_idx} -> #{candidate} (cycle={ci}, sub={si})"
                        );
                    }
                }
            }
        }

        // Keep `*out_day_off >= 0` so negative offsets never push 1970-01-XX
        // into 1969 inside `days_since_year(..., 1970)`.
        if ok != 0 && !out_day_off.is_null() && !out_time_off.is_null() && weather_tables_ready(t) {
            let g = &t.w.globals;
            let ci = get::<u32>(t.g(g.active_cycle_idx)) as usize;
            let si = get::<u32>(t.g(g.active_season_idx)) as usize;
            let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
            let num_days = i32::from((*(*sets.add(ci)).cycles.add(si)).count);
            if num_days > 0 {
                let mut day_off = *out_day_off;
                while day_off < 0 {
                    day_off += num_days;
                }
                let clk = get::<DateTime>(t.g(g.clock));
                let raw_days = t.days_since_year(&clk, 1970);
                if raw_days + day_off <= 0 && *out_time_off < 0.0 {
                    day_off += num_days;
                }
                *out_day_off = day_off;
            }
        }
    }
    ok
}

/// Fix 2b: Never leave `force_type_idx` stuck when `allow_fallback == 0` fails lookup
/// in free roam, while preserving active mission, atmosphere preset, and scripted-only
/// (e.g. hurricane) weather transitions.
pub(crate) extern "system" fn hook_handoff_to_dynamic(type_idx: i32, allow_fallback: u8) {
    handoff_to_dynamic(at(), type_idx, allow_fallback);
}

fn handoff_to_dynamic(t: &At, type_idx: i32, allow_fallback: u8) {
    let before = unsafe { Shown::read(t) };
    let orig: extern "system" fn(i32, u8) =
        unsafe { std::mem::transmute(ORIG_HANDOFF_TO_DYNAMIC.load(Ordering::Acquire)) };
    orig(type_idx, allow_fallback);

    unsafe {
        let g = &t.w.globals;
        let force = get::<i32>(t.g(g.force_type_idx));
        let over = get::<i32>(t.g(g.over_type_idx));
        let on_mission = get::<u8>(t.g(g.on_mission_flag));
        let active_presets = get_active_preset_count(t);
        let scripted_only = is_scripted_only_weather(t, type_idx) || is_scripted_only_weather(t, force);
        if should_fallback_unmapped_handoff(allow_fallback, force, over, on_mission, active_presets, scripted_only) {
            tracing::debug!("weather: unmapped handoff for type #{type_idx}, falling back to dynamic");
            if smooth() {
                t.clear_forced_weather();
                expect_schedule();
                return;
            }
            orig(type_idx, 1);
            if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
                t.clear_forced_weather();
            }
        } else if force < 0 && over == -1 && before.mostly() == type_idx {
            // The schedule was moved to this type, or to its season's kind of it: the sky should
            // stay as it is. (A type that is not on screen is a script's cut.)
            expect_schedule();
        }
    }
}

/// Fix 2c: Also clear `persist_after_over` when `CLEAR_WEATHER_TYPE_PERSIST`
/// runs mid-overtime transition, and record the explicit clear so mission/scripted
/// overtime preservation respects it.
pub(crate) extern "system" fn hook_clear_weather_persist() {
    clear_weather_persist(at());
}

fn clear_weather_persist(t: &At) {
    unsafe {
        let g = &t.w.globals;
        let force = get::<i32>(t.g(g.force_type_idx));
        let over = get::<i32>(t.g(g.over_type_idx));
        let pers_after = get::<u8>(t.g(g.persist_after_over));
        if over != -1 {
            EXPLICIT_OVER_CLEAR.store(over, Ordering::Release);
        }
        if force < 0 && over != -1 && pers_after == 1 {
            put::<u8>(t.g(g.persist_after_over), 0);
            tracing::debug!("weather: cleared mid-overtime persist flag for type #{over}");
        }
        if over != -1 && smooth() {
            // The title would drop the change under way in this frame, together with the lock below
            // it. It ends first, and then the schedule follows.
            put::<u8>(t.g(g.persist_after_over), 0);
            return;
        }
    }
    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(ORIG_CLEAR_WEATHER_PERSIST.load(Ordering::Acquire)) };
    orig();
}

/// Ends a lock (`force_type_idx`), or lets the timed change over it end without one.
unsafe fn end_lock(t: &At) {
    let g = &t.w.globals;
    unsafe {
        let force = get::<i32>(t.g(g.force_type_idx));
        if smooth() && force >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
            handoff_to_dynamic(t, force, 0);
        } else {
            clear_weather_persist(t);
        }
        if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
            t.clear_forced_weather();
        }
    }
    expect_schedule();
}

/// Fix 5: Implement `_RESET_WEATHER_OVERRIDES` (empty lock/unlock stub in this build),
/// without clobbering active mission or atmosphere-preset weather.
pub(crate) extern "system" fn hook_reset_weather_overrides(ctx: usize) -> i64 {
    reset_weather_overrides(at(), ctx)
}

fn reset_weather_overrides(t: &At, ctx: usize) -> i64 {
    let orig: extern "system" fn(usize) -> i64 =
        unsafe { std::mem::transmute(ORIG_RESET_WEATHER_OVERRIDES.load(Ordering::Acquire)) };
    let ret = orig(ctx);
    if ctx == 0 {
        return ret;
    }

    unsafe {
        // Negative arg count at ctx+16 is a native-ID discovery query, not a script call.
        let arg_count = get::<i32>(ctx + 16);
        if arg_count < 0 {
            return ret;
        }
        t.lock_mutex();
        let g = &t.w.globals;
        let on_mission = get::<u8>(t.g(g.on_mission_flag));
        let active_presets = get_active_preset_count(t);
        if should_reset_overrides_run(on_mission, active_presets) {
            let force = get::<i32>(t.g(g.force_type_idx));
            let over = get::<i32>(t.g(g.over_type_idx));
            let freeze = get::<u8>(t.g(g.freeze_weather));
            let pers_after = get::<u8>(t.g(g.persist_after_over));
            if force >= 0 || freeze != 0 || (over != -1 && pers_after == 1) {
                put::<u8>(t.g(g.freeze_weather), 0);
                if over != -1 && pers_after == 1 {
                    put::<u8>(t.g(g.persist_after_over), 0);
                }
                end_lock(t);
                tracing::debug!("weather: _RESET_WEATHER_OVERRIDES cleared residual lock/freeze");
            }
        }
        t.unlock_mutex();
    }
    ret
}

/// The day before in a schedule of `num_days` (not 0) that repeats.
fn day_before(day: u32, num_days: u32) -> u32 {
    (day % num_days + num_days - 1) % num_days
}

/// Fix 4: Fix unsigned `(day_idx - 1) % num_days` wraparound on day 0.
pub(crate) extern "system" fn hook_get_prev_day_pattern(state: *const SeasonDayState) -> usize {
    get_prev_day_pattern(at(), state)
}

fn get_prev_day_pattern(t: &At, state: *const SeasonDayState) -> usize {
    let orig = |state| {
        let address = ORIG_GET_PREV_DAY_PATTERN.load(Ordering::Acquire);
        let f: extern "system" fn(*const SeasonDayState) -> usize = unsafe { std::mem::transmute(address) };
        f(state)
    };
    if state.is_null() || !unsafe { weather_tables_ready(t) } {
        return orig(state);
    }

    unsafe {
        let g = &t.w.globals;
        let s = *state;
        let set_count = get::<u16>(t.g(g.weather_set_count));
        if s.cycle_idx >= u32::from(set_count) {
            return orig(state);
        }
        let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
        let set = *sets.add(s.cycle_idx as usize);
        if set.cycles.is_null() || s.season_idx >= u32::from(set.count) {
            return orig(state);
        }
        let cyc = *set.cycles.add(s.season_idx as usize);
        let num_days = u32::from(cyc.count);
        if cyc.days.is_null() || num_days == 0 {
            return orig(state);
        }

        if s.day_idx == 0 {
            let n = DAY0_WRAPS_FIXED.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_power_of_two() {
                tracing::debug!("weather: day-0 previous-day wraparound prevented ({n}x)");
            }
        }
        let prev_idx = day_before(s.day_idx, num_days);
        let pat_idx = *cyc.days.add(prev_idx as usize) as usize;
        let pat_count = usize::from(get::<u16>(t.g(g.day_patterns_count)));
        if pat_idx >= pat_count {
            return orig(state);
        }
        let pat_base = get::<usize>(t.g(g.day_patterns_ptr));
        pat_base + pat_idx * std::mem::size_of::<DayPattern>()
    }
}

/// Fix 3c: Align forecast/check queries with `time_offset`.
pub(crate) extern "system" fn hook_eval_offset_hours(hours_ahead: f32, out: *mut WeatherEvalOut) {
    let t = at();
    let time_off_hours = unsafe { get::<f32>(t.g(t.w.globals.time_offset)) } * 24.0;
    let orig: extern "system" fn(f32, *mut WeatherEvalOut) =
        unsafe { std::mem::transmute(ORIG_EVAL_OFFSET_HOURS.load(Ordering::Acquire)) };
    orig(hours_ahead + time_off_hours, out);
}

/// Fix 3a: Align Stage-2 overtime release probe and `hold_until_epoch_sec` to
/// the shifted `(clock + day_offset + time_offset)` domain.
pub(crate) extern "system" fn hook_update_overtime(allow_complete: u8) -> u8 {
    update_overtime(at(), allow_complete)
}

fn update_overtime(t: &At, allow_complete: u8) -> u8 {
    let orig: extern "system" fn(u8) -> u8 =
        unsafe { std::mem::transmute(ORIG_UPDATE_OVERTIME.load(Ordering::Acquire)) };

    unsafe {
        let g = &t.w.globals;
        let over_before = get::<i32>(t.g(g.over_type_idx));
        if over_before == -1 {
            EXPLICIT_OVER_CLEAR.store(-1, Ordering::Release);
            return 0;
        }
        let saved_clear = EXPLICIT_OVER_CLEAR.load(Ordering::Acquire);
        if saved_clear != -1 && saved_clear != over_before {
            EXPLICIT_OVER_CLEAR.store(-1, Ordering::Release);
        }

        // Guard against 0/0 NaN if duration <= 0 or NaN.
        let mut dur_ms = get::<f32>(t.g(g.over_dur_ms));
        if !(dur_ms > 0.0) {
            dur_ms = 1.0;
            put::<f32>(t.g(g.over_dur_ms), dur_ms);
            put::<f32>(t.g(g.over_rem_ms), 0.0);
        }

        let pers_before = get::<u8>(t.g(g.persist_after_over));
        let rel_pending_before = get::<u8>(t.g(g.release_pending));
        let dt = get::<f32>(t.g(g.frame_dt));
        let rem_before = get::<f32>(t.g(g.over_rem_ms));

        if allow_complete == 0 || rel_pending_before != 1 {
            let on_mission = get::<u8>(t.g(g.on_mission_flag));
            let active_presets = get_active_preset_count(t);
            let scripted_only = is_scripted_only_weather(t, over_before);
            let explicitly_cleared = EXPLICIT_OVER_CLEAR.load(Ordering::Acquire) == over_before;

            // Preserve scripted mission/preset/hurricane overtime transitions whose
            // caller passed `bPersist=0` (exposed by Fix 1): promoting `persist_after_over`
            // on the completing tick lets vanilla lock the target weather instead of
            // dropping it back to sunny seasonal weather.
            let promoted_persist = allow_complete != 0
                && overtime_will_complete(rem_before, dur_ms, dt)
                && should_preserve_overtime_as_persist(
                    on_mission,
                    active_presets,
                    rel_pending_before,
                    pers_before,
                    over_before,
                    scripted_only,
                    explicitly_cleared,
                );
            if promoted_persist {
                put::<u8>(t.g(g.persist_after_over), 1);
            }

            let done = orig(allow_complete);
            if done != 0 {
                EXPLICIT_OVER_CLEAR.store(-1, Ordering::Release);
                if promoted_persist {
                    tracing::debug!(
                        "weather: preserved scripted/mission overtime type #{over_before} as persistent"
                    );
                }
            } else if promoted_persist {
                put::<u8>(t.g(g.persist_after_over), 0);
            }

            // Fix 2b (overtime completion path): if Stage 1 finished with
            // persist_after_over == 0 and HandoffToDynamic(over_before, 0)
            // left force_type_idx set, release smoothly now that over_type_idx is -1
            // (free roam + seasonal weather only).
            if done != 0 && !promoted_persist && allow_complete != 0 && rel_pending_before == 0 && pers_before == 0 {
                let force_after = get::<i32>(t.g(g.force_type_idx));
                let over_after = get::<i32>(t.g(g.over_type_idx));
                let scripted_after = scripted_only || is_scripted_only_weather(t, force_after);
                let unmapped = should_fallback_unmapped_handoff(
                    0,
                    force_after,
                    over_after,
                    on_mission,
                    active_presets,
                    scripted_after,
                );
                if smooth() {
                    // The change has ended and its type is what is on screen, but below it is still
                    // the weather from before. No season has the base types that scripts name
                    // (rain), so the schedule would be there in the next frame.
                    let let_go = unmapped || (explicitly_cleared && force_after >= 0 && over_after == -1);
                    if let_go {
                        t.clear_forced_weather();
                    }
                    if over_after == -1 && (force_after < 0 || let_go) && is_type(t, over_before) {
                        Shown::only(over_before).write(t);
                        expect_schedule();
                    }
                } else if unmapped {
                    let handoff: extern "system" fn(i32, u8) =
                        std::mem::transmute(ORIG_HANDOFF_TO_DYNAMIC.load(Ordering::Acquire));
                    handoff(over_before, 1);
                    if get::<i32>(t.g(g.force_type_idx)) >= 0 && get::<i32>(t.g(g.over_type_idx)) == -1 {
                        t.clear_forced_weather();
                    }
                    tracing::debug!("weather: released unmapped overtime handoff for type #{over_before}");
                }
            }
            return done;
        }

        // Match the title's exact completion threshold (`FUN_142371b40`).
        if !overtime_will_complete(rem_before, dur_ms, dt) {
            return orig(allow_complete);
        }

        // Let the title finish Stage 1 cleanly without running its mismatched Stage-2 block.
        let rel_dur = get::<f32>(t.g(g.release_dur));
        put::<u8>(t.g(g.release_pending), 0);
        let done = orig(allow_complete);
        if done == 0 {
            put::<u8>(t.g(g.release_pending), 1);
            return 0;
        }
        EXPLICIT_OVER_CLEAR.store(-1, Ordering::Release);

        let cur_clock = get::<DateTime>(t.g(g.clock));
        if !clock_is_valid(&cur_clock) {
            return 1;
        }

        let mut ms_per_min = t.get_ms_per_game_min();
        if ms_per_min <= 0 {
            ms_per_min = 5000;
        }
        let base_game_sec = (rel_dur * 60_000.0) / (ms_per_min as f32);
        let mut cur_scale = get::<f32>(t.g(g.clock_time_scale));
        if cur_scale <= 0.0 {
            cur_scale = 1.0;
        }

        let day_off = get::<i32>(t.g(g.day_offset));
        let time_off = get::<f32>(t.g(g.time_offset));
        let time_off_sec = (time_off * 86_400.0) as i32;

        let mut probe = cur_clock;
        t.add_seconds(&mut probe, (cur_scale * base_game_sec) as i32);
        let future_scale = t.get_time_scale_for_tod(time_of_day_fraction(&probe));
        if future_scale > cur_scale {
            probe = cur_clock;
            t.add_seconds(&mut probe, (future_scale * base_game_sec) as i32);
        }

        // Include `time_offset` before probing dynamic weather.
        t.add_seconds(&mut probe, time_off_sec);
        let mut probe_copy = probe;
        let mut sd_state = SeasonDayState::default();
        let mut eval_out = WeatherEvalOut::default();
        t.eval_dynamic_at_date(&mut probe_copy, &mut sd_state, &mut eval_out);

        if smooth() && is_type(t, over_before) && is_type(t, eval_out.next_type as i32) {
            // From the type on screen, whatever is below it by now.
            t.clear_forced_weather();
            let shown = Shown { prev: over_before, next: eval_out.next_type as i32, interp: 0.0 };
            start_fade(t, Fade { shown, last: true }, rel_dur);
        } else {
            t.start_overtime_weather(eval_out.next_type, rel_dur, 0);
        }
        put::<u8>(t.g(g.release_pending), 0);
        put::<i32>(t.g(g.hold_until_epoch_sec), 0);

        if eval_out.interp < 1.0 {
            let shifted_frac = time_of_day_fraction(&probe_copy);
            let seg_end = t.find_segment_end_time(&sd_state, shifted_frac);
            let seg_start = t.find_segment_start_time(&sd_state, shifted_frac);
            let trans_frac = get::<f32>(t.g(g.transition_frac));
            let hold_frac = (seg_start + trans_frac * (seg_end - seg_start)).clamp(0.0, 0.9999);

            let (mut h, mut m, mut s) = (0u32, 0u32, 0u32);
            t.frac_day_to_hms(hold_frac, &mut h, &mut m, &mut s);

            // Compute `hold_until` in the same shifted clock domain as expiry checks.
            let mut shifted_now = cur_clock;
            t.add_days(&mut shifted_now, day_off);
            t.add_seconds(&mut shifted_now, time_off_sec);

            let mut hold_date = shifted_now;
            hold_date.hour = h.min(23) as i32;
            hold_date.minute = m.min(59) as i32;
            hold_date.second = s.min(59) as i32;
            hold_date.ms = 0;

            if t.diff_seconds(&shifted_now, &hold_date) < 0 {
                t.add_days(&mut hold_date, 1);
            }
            put::<i32>(t.g(g.hold_until_epoch_sec), t.epoch_seconds(&hold_date, 1970));
        }

        tracing::debug!(
            "weather: synced Stage-2 release -> type #{} (rel={rel_dur:.0}s, hold={})",
            eval_out.next_type,
            get::<i32>(t.g(g.hold_until_epoch_sec))
        );
    }
    1
}

pub(crate) extern "system" fn hook_weather_clock_save(save_buf: usize) -> i64 {
    let orig: extern "system" fn(usize) -> i64 =
        unsafe { std::mem::transmute(ORIG_WEATHER_CLOCK_SAVE.load(Ordering::Acquire)) };
    let ret = orig(save_buf);
    if let Ok(mut wd) = watchdog().lock() {
        wd.last_save_at = Some(Instant::now());
    }
    ret
}

pub(crate) extern "system" fn hook_weather_clock_load(save_buf: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(ORIG_WEATHER_CLOCK_LOAD.load(Ordering::Acquire)) };
    let ret = orig(save_buf);
    PENDING_SEASON_SYNC.store(true, Ordering::Release);
    EXPLICIT_OVER_CLEAR.store(-1, Ordering::Release);
    // SAFETY: as the title's own load, which has just written the weather's globals.
    unsafe { cancel_fade(at()) };
    if let Ok(mut wd) = watchdog().lock() {
        wd.lock_accum_sec = 0.0;
        wd.mission_ended_at = None;
    }
    ret
}

/// On the weather thread, discard only a transition owned by the outgoing scene.
pub(super) unsafe fn cancel_fade(t: &At) {
    unsafe {
        if our_fade(t).is_some() {
            clear_transition(t);
        }
    }
    FADE.store(NO_FADE, Ordering::Release);
    RELEASED.store(0, Ordering::Release);
}

unsafe fn release_weather_lock_on_game_thread(t: &At, reason: &str) {
    unsafe {
        t.lock_mutex();
        let g = &t.w.globals;
        let old_force = get::<i32>(t.g(g.force_type_idx));
        let old_freeze = get::<u8>(t.g(g.freeze_weather));

        put::<u8>(t.g(g.freeze_weather), 0);
        put::<i32>(t.g(g.override_type_idx), -1);
        put::<u8>(t.g(g.release_pending), 0);
        if get::<i32>(t.g(g.over_type_idx)) != -1 && get::<u8>(t.g(g.persist_after_over)) == 1 {
            put::<u8>(t.g(g.persist_after_over), 0);
        }
        if get::<i32>(t.g(g.force_type_idx)) >= 0 {
            end_lock(t);
        }
        expect_schedule();
        t.unlock_mutex();
        tracing::info!("weather: released orphaned lock (force=#{old_force}, frozen={old_freeze}) — {reason}");
    }
}

unsafe fn sync_season_on_game_thread(t: &At, target_rank: i32) {
    if !(0..MAX_SUBSEASONS as i32).contains(&target_rank) {
        return;
    }
    let dst_ci = (target_rank as usize) / 2;
    let dst_si = (target_rank as usize) % 2;
    unsafe {
        let g = &t.w.globals;
        let set_count = usize::from(get::<u16>(t.g(g.weather_set_count)));
        let sets = get::<*const SetEntry>(t.g(g.weather_sets_ptr));
        if sets.is_null() || dst_ci >= set_count {
            return;
        }
        let set = *sets.add(dst_ci);
        if set.cycles.is_null() || dst_si >= usize::from(set.count) {
            return;
        }
        let cyc = *set.cycles.add(dst_si);
        let cur_ci = get::<u32>(t.g(g.active_cycle_idx));
        let cur_si = get::<u32>(t.g(g.active_season_idx));

        t.lock_weather_mutex();
        t.set_weather_cycle_season(set.hash, cyc.hash);
        t.unlock_weather_mutex();
        tracing::info!(
            "weather: synced season ({cur_ci}, {cur_si}) -> ({dst_ci}, {dst_si}) (DOY {})",
            cyc.day_of_year
        );
    }
}

/// Fix 3b (stale hold timer), Fix 6 (monotonic season sync), and Fix 7
/// (free-roam orphaned-lock watchdog).
pub(crate) extern "system" fn hook_update_dynamic() {
    update_dynamic(at(), Instant::now());
}

fn update_dynamic(t: &At, now: Instant) {
    unsafe { t.refresh_globe() };

    // Fix 3b: Clear expired or mismatched hold timer before dynamic evaluation.
    unsafe {
        let g = &t.w.globals;
        let hold = get::<i32>(t.g(g.hold_until_epoch_sec));
        if hold > 0 {
            let clk = get::<DateTime>(t.g(g.clock));
            if clock_is_valid(&clk) {
                let mut shifted = clk;
                let day_off = get::<i32>(t.g(g.day_offset));
                let time_off = get::<f32>(t.g(g.time_offset));
                t.add_days(&mut shifted, day_off);
                t.add_seconds(&mut shifted, (time_off * 86_400.0) as i32);
                let now_sec = i64::from(t.epoch_seconds(&shifted, 1970));
                let hold64 = i64::from(hold);
                if hold64 < now_sec || hold64 > now_sec + 86_400 {
                    put::<i32>(t.g(g.hold_until_epoch_sec), 0);
                    expect_schedule();
                    tracing::debug!("weather: cleared stale/mismatched hold timer ({:+}h)", (hold64 - now_sec) / 3600);
                }
            }
        }
    }

    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(ORIG_UPDATE_DYNAMIC.load(Ordering::Acquire)) };
    // SAFETY: on the title thread, around its own dynamic update.
    unsafe {
        let before = before_schedule(t);
        orig();
        after_schedule(t, before);
    }
    // SAFETY: still on the title thread, immediately after its dynamic update.
    unsafe { crate::rain::tick() };

    unsafe {
        if !weather_tables_ready(t) {
            return;
        }
        let g = &t.w.globals;
        let clk = get::<DateTime>(t.g(g.clock));
        if !clock_is_valid(&clk) {
            return;
        }

        // Follow the displayed date, independent of the seasonal weather offsets.
        static CLOCK: std::sync::Mutex<WindowClock> = std::sync::Mutex::new(WindowClock {
            previous: None, offset: 0,
        });
        let sample = CLOCK.lock().unwrap_or_else(|e| e.into_inner()).sample(&clk);
        larp_gpu::set_window_night(sample);
        globes::draw(t, sample >> 24);

        // Prime the runtime `DayPattern` map once tables are populated.
        let _ = ensure_season_map(t);

        let on_mission = get::<u8>(t.g(g.on_mission_flag));
        let active_presets = get_active_preset_count(t);
        let clock_paused = get::<u8>(t.g(g.clock_paused_flag));
        let force_type = get::<i32>(t.g(g.force_type_idx));
        let over_type = get::<i32>(t.g(g.over_type_idx));
        let pers_after = get::<u8>(t.g(g.persist_after_over));
        let rel_pending = get::<u8>(t.g(g.release_pending));
        let frozen = get::<u8>(t.g(g.freeze_weather));
        let override_type = get::<i32>(t.g(g.override_type_idx));
        let script_prev = get::<i32>(t.g(g.script_trans_prev));
        let script_next = get::<i32>(t.g(g.script_trans_next));
        let cur_ci = get::<u32>(t.g(g.active_cycle_idx));
        let cur_si = get::<u32>(t.g(g.active_season_idx));
        let cur_rank = (cur_ci * 2 + cur_si) as i32;
        let story_min_rank = query_story_min_rank(t);
        let is_scripted_only_lock = force_type >= 0 && is_scripted_only_weather(t, force_type);

        let release_in_flight = rel_pending != 0 || (over_type != -1 && pers_after == 0);
        let script_trans_active = script_prev != -1 && script_next != -1;

        let mut release_reason: Option<&'static str> = None;
        let mut sync_target: Option<i32> = None;
        let mut seen_weather = false;

        if let Ok(mut wd) = watchdog().lock() {
            let elapsed_sec = wd
                .last_tick_at
                .map(|prev| now.saturating_duration_since(prev).as_secs_f32().min(0.25))
                .unwrap_or(0.0);
            seen_weather = wd.last_tick_at.replace(now).is_some();

            let sec_key = clk.hour * 3600 + clk.minute * 60 + clk.second;
            if sec_key != wd.last_clock_sec_key {
                wd.last_clock_sec_key = sec_key;
                wd.last_clock_adv_at = Some(now);
            }
            let clock_running = clock_paused == 0
                && wd
                    .last_clock_adv_at
                    .is_some_and(|t0| now.saturating_duration_since(t0) < CLOCK_RUNNING_WINDOW);

            if (wd.prev_on_mission != 0 && on_mission == 0)
                || (wd.prev_active_presets > 0 && active_presets == 0)
            {
                wd.mission_ended_at = Some(now);
                wd.lock_accum_sec = 0.0;
            }
            wd.prev_on_mission = on_mission;
            wd.prev_active_presets = active_presets;

            if story_min_rank != wd.last_story_rank {
                if wd.last_story_rank >= 0 && story_min_rank > wd.last_story_rank {
                    PENDING_SEASON_SYNC.store(true, Ordering::Release);
                }
                wd.last_story_rank = story_min_rank;
            }

            // Fix 6: Monotonic season reconciliation (never demotes subseasons and never
            // overrides special non-seasonal cycle sets or explicit weather overrides).
            if PENDING_SEASON_SYNC.load(Ordering::Acquire) {
                if cur_ci < 4 && story_min_rank <= cur_rank {
                    PENDING_SEASON_SYNC.store(false, Ordering::Release);
                } else if should_sync_season(
                    cur_ci,
                    override_type,
                    on_mission,
                    active_presets,
                    force_type,
                    frozen,
                    over_type,
                    script_trans_active,
                ) {
                    PENDING_SEASON_SYNC.store(false, Ordering::Release);
                    sync_target = Some(story_min_rank);
                }
            }

            // Fix 7: Free-roam orphaned-lock / freeze watchdog.
            let recent_mission = wd
                .mission_ended_at
                .is_some_and(|t0| now.saturating_duration_since(t0) < RECENT_WINDOW);
            let recent_save = wd
                .last_save_at
                .is_some_and(|t0| now.saturating_duration_since(t0) < RECENT_WINDOW);
            if let Some((target_sec, why)) = watchdog_policy(
                cur_ci,
                on_mission,
                active_presets,
                release_in_flight,
                script_trans_active,
                force_type,
                frozen,
                is_scripted_only_lock,
                recent_mission,
                recent_save,
            ) {
                if force_type != wd.tracked_lock_type || frozen != wd.tracked_frozen {
                    wd.tracked_lock_type = force_type;
                    wd.tracked_frozen = frozen;
                    wd.lock_accum_sec = 0.0;
                }
                if clock_running {
                    wd.lock_accum_sec += elapsed_sec;
                    if wd.lock_accum_sec >= target_sec {
                        wd.lock_accum_sec = 0.0;
                        wd.tracked_lock_type = -2;
                        wd.tracked_frozen = 0;
                        wd.mission_ended_at = None;
                        release_reason = Some(why);
                    }
                }
            } else {
                wd.lock_accum_sec = 0.0;
                wd.tracked_lock_type = -2;
                wd.tracked_frozen = 0;
            }
        }

        if let Some(target_rank) = sync_target {
            sync_season_on_game_thread(t, target_rank);
            // (Right after a start or a load nothing has been on screen that it could fade from.)
            if seen_weather {
                expect_schedule();
            }
        }
        if let Some(why) = release_reason {
            release_weather_lock_on_game_thread(t, why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Fade, Shown, day_before, fade_id, plan_fade};

    /// The build the weather's table is for.
    const BUILD: &str = larp_game::RETAIL_BLAKE3;

    #[test]
    fn a_fade_starts_as_the_sky_looks_and_ends_with_the_schedules_weather() {
        let shown = |prev, next, interp| Shown { prev, next, interp };
        let schedule = shown(1, 2, 0.8);
        // What the eye cannot tell apart is left to the schedule.
        assert_eq!(plan_fade(Shown::only(2), shown(1, 2, 0.98)), None);
        assert_eq!(plan_fade(shown(2, 1, 0.2), schedule), None);
        // One type, also where the title has two of it or the way has only just begun.
        for before in [Shown::only(8), shown(8, 3, 0.0), shown(3, 8, 1.0)] {
            assert_eq!(plan_fade(before, schedule), Some(Fade { shown: shown(8, 2, 0.0), last: true }));
        }
        // Two types: on to the schedule's, back to it, or first to the nearer of the two.
        assert_eq!(plan_fade(shown(8, 2, 0.25), schedule), Some(Fade { shown: shown(8, 2, 0.25), last: true }));
        assert_eq!(plan_fade(shown(2, 8, 0.75), schedule), Some(Fade { shown: shown(8, 2, 0.25), last: true }));
        assert_eq!(plan_fade(shown(8, 9, 0.75), schedule), Some(Fade { shown: shown(8, 9, 0.75), last: false }));
        assert_eq!(plan_fade(shown(8, 9, 0.25), schedule), Some(Fade { shown: shown(9, 8, 0.75), last: false }));
        assert_ne!(fade_id(8, 2, true), fade_id(8, 2, false));
        assert_ne!(fade_id(8, 2, true), fade_id(2, 8, true));
    }

    #[test]
    fn the_day_before_the_first_is_the_last() {
        assert_eq!([0, 1, 53].map(|day| day_before(day, 54)), [53, 0, 52]);
        assert_eq!(day_before(0, 1), 0);
        // The title's own `(day - 1) % days` goes through 2^32 and ends elsewhere.
        assert_ne!(0u32.wrapping_sub(1) % 54, 53);
    }

    /// The title's weather as its code has it (read from the build's own instructions), on an
    /// image with this build's addresses: the hooks run on it frame by frame.
    pub(super) mod sim {
        use super::super::*;
        use super::BUILD;
        use std::cell::Cell;
        use std::sync::MutexGuard;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };

        thread_local! {
            /// `LARP_WEATHER_SMOOTH=0`.
            pub(in super::super) static ABRUPT: Cell<bool> = const { Cell::new(false) };
            static BASE: Cell<usize> = const { Cell::new(0) };
            /// The condition of the story that holds.
            static STORY: Cell<u32> = const { Cell::new(0) };
        }

        const DT: f32 = 0.1;
        /// Game milliseconds in a frame: a minute of the game's in two seconds.
        const GAME_MS: i64 = 3000;
        const DAY_MS: i64 = 86_400_000;
        /// Base types that no season has.
        const SUNNY: i32 = 1;
        const RAIN: i32 = 8;
        const HURRICANE: i32 = 11;
        const TYPES: usize = 80;
        const DAYS: usize = 3;
        const SMOOTHEST: f32 = MAX_STEP + 0.01;

        fn title() -> At {
            let w = larp_game::hooks::hooks(BUILD).and_then(|h| h.weather).expect("weather hook table");
            At { w, base: BASE.get(), globe_model: false }
        }

        /// (Months of 28 days, for the simulation alone.)
        fn ms(d: &DateTime) -> i64 {
            let days = i64::from(((d.year - 1970) * 12 + d.month) * 28 + d.day - 1);
            days * DAY_MS + i64::from((d.hour * 60 + d.minute) * 60 + d.second) * 1000 + i64::from(d.ms)
        }

        fn date(ms: i64) -> DateTime {
            let (days, rest) = (ms.div_euclid(DAY_MS) as i32, ms.rem_euclid(DAY_MS) as i32);
            DateTime {
                weekday: 0,
                day: days % 28 + 1,
                month: days / 28 % 12,
                year: 1970 + days / 336,
                hour: rest / 3_600_000,
                minute: rest / 60_000 % 60,
                second: rest / 1000 % 60,
                ms: rest % 1000,
            }
        }

        unsafe fn pattern(t: &At, state: &SeasonDayState) -> DayPattern {
            let g = &t.w.globals;
            unsafe {
                let set = *get::<*const SetEntry>(t.g(g.weather_sets_ptr)).add(state.cycle_idx as usize);
                let cycle = *set.cycles.add(state.season_idx as usize);
                *get::<*const DayPattern>(t.g(g.day_patterns_ptr)).add(*cycle.days.add(state.day_idx as usize) as usize)
            }
        }

        extern "system" fn nothing(_: usize) {}
        extern "system" fn condition(hash: u32) -> u8 {
            u8::from(hash == STORY.get())
        }
        extern "system" fn ms_per_min() -> i32 {
            2000
        }
        extern "system" fn add_days(d: *mut DateTime, n: i32) -> u64 {
            unsafe { *d = date(ms(&*d) + i64::from(n) * DAY_MS) };
            0
        }
        extern "system" fn add_seconds(d: *mut DateTime, n: i32) -> u64 {
            unsafe { *d = date(ms(&*d) + i64::from(n) * 1000) };
            0
        }
        extern "system" fn diff_seconds(a: *const DateTime, b: *const DateTime) -> i32 {
            unsafe { ((ms(&*b) - ms(&*a)) / 1000) as i32 }
        }
        extern "system" fn epoch_seconds(d: *const DateTime, _: u32) -> i32 {
            unsafe { (ms(&*d) / 1000) as i32 }
        }
        extern "system" fn days_since_year(d: *const DateTime, _: u32) -> i32 {
            unsafe { (ms(&*d) / DAY_MS) as i32 }
        }
        extern "system" fn time_scale(_: f32) -> f32 {
            1.0
        }
        extern "system" fn to_hms(frac: f32, h: *mut u32, m: *mut u32, s: *mut u32) {
            let sec = (frac * 86_400.0) as u32;
            unsafe { (*h, *m, *s) = (sec / 3600, sec / 60 % 60, sec % 60) };
        }
        extern "system" fn segment_end(state: *const SeasonDayState, frac: f32) -> f32 {
            let pat = unsafe { pattern(&title(), &*state) };
            (0..usize::from(pat.count_t)).map(|i| unsafe { *pat.cum_times.add(i) }).find(|&c| c > frac).unwrap_or(1.0)
        }
        extern "system" fn segment_start(state: *const SeasonDayState, frac: f32) -> f32 {
            let pat = unsafe { pattern(&title(), &*state) };
            let ends = (0..usize::from(pat.count_t)).map(|i| unsafe { *pat.cum_times.add(i) });
            ends.filter(|&c| c <= frac).fold(0.0, f32::max)
        }

        /// title+0x158_12E0.
        extern "system" fn eval(d: *mut DateTime, state: *mut SeasonDayState, out: *mut WeatherEvalOut) -> u64 {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                add_days(d, get(t.g(g.day_offset)));
                *state = SeasonDayState {
                    cycle_idx: get(t.g(g.active_cycle_idx)),
                    season_idx: get(t.g(g.active_season_idx)),
                    day_idx: days_since_year(d, 1970) as u32 % DAYS as u32,
                };
                let pat = pattern(&t, &*state);
                let before = *(get_prev_day_pattern(&t, state) as *const DayPattern);
                let frac = time_of_day_fraction(&*d);
                let trans = get::<f32>(t.g(g.transition_frac));
                let end = |i: usize| *pat.cum_times.add(i);
                let i = (0..usize::from(pat.count_t)).find(|&i| end(i) > frac).unwrap_or(0);
                let (prev, start) = if i == 0 {
                    (*before.arr_b.add(usize::from(before.count_b) - 1), 0.0)
                } else {
                    (*pat.arr_b.add(i - 1), end(i - 1))
                };
                let held = get::<i32>(t.g(g.hold_until_epoch_sec)) > 0;
                let interp = if held { 1.0 } else { ((frac - start) / ((end(i) - start) * trans)).min(1.0) };
                *out = WeatherEvalOut { prev_type: prev, next_type: *pat.arr_b.add(i), interp };
            }
            0
        }

        fn now_eval(t: &At) -> WeatherEvalOut {
            let g = &t.w.globals;
            let (mut state, mut out) = (SeasonDayState::default(), WeatherEvalOut::default());
            unsafe {
                let mut d = get::<DateTime>(t.g(g.clock));
                add_seconds(&mut d, (get::<f32>(t.g(g.time_offset)) * 86_400.0) as i32);
                eval(&mut d, &mut state, &mut out);
            }
            out
        }

        /// title+0x237_0EB0.
        extern "system" fn start_overtime(type_idx: u32, sec: f32, persist: u8) {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                if type_idx != u32::MAX && type_idx >= get::<u32>(t.g(g.type_count)) {
                    return;
                }
                put(t.g(g.over_rem_ms) + 4, 0f32);
                put(t.g(g.over_type_idx), type_idx);
                put(t.g(g.over_dur_ms), sec * 1000.0);
                put(t.g(g.over_rem_ms), sec * 1000.0);
                put(t.g(g.persist_after_over), persist);
            }
        }

        /// title+0x237_0E20.
        fn end_release(t: &At, hold_too: bool) {
            let g = &t.w.globals;
            unsafe {
                put(t.g(g.release_dur), 0f32);
                put(t.g(g.release_pending), 0u8);
                if hold_too {
                    put(t.g(g.hold_until_epoch_sec), 0i32);
                }
            }
        }

        /// title+0x237_0E70.
        extern "system" fn clear_forced() -> u64 {
            let t = title();
            let g = &t.w.globals;
            unsafe { put(t.g(g.force_type_idx), -1i32) };
            start_overtime(u32::MAX, 0.0, 1);
            unsafe { put(t.g(g.freeze_weather), 0u8) };
            end_release(&t, false);
            0
        }

        /// title+0x237_0940.
        fn end_transition(t: &At) {
            unsafe {
                clear_transition(t);
                for at in [TRANS_INTERP, TRANS_SEC, TRANS_GONE] {
                    put(t.g(t.w.globals.script_trans_next + at), 0f32);
                }
            }
        }

        fn show(t: &At, type_idx: i32) {
            let interp = unsafe { get(t.g(t.w.globals.type_interp)) };
            unsafe { Shown { interp, ..Shown::only(type_idx) }.write(t) };
        }

        /// title+0x237_1E60: what a script's lock is.
        fn persist(t: &At, type_idx: i32) {
            let g = &t.w.globals;
            end_transition(t);
            show(t, type_idx);
            unsafe {
                put(t.g(g.hold_until_epoch_sec), 0i32);
                put(t.g(g.force_type_idx), type_idx);
            }
            start_overtime(u32::MAX, 0.0, 1);
        }

        /// title+0x237_0A60.
        extern "system" fn title_find(type_idx: i32, day_off: *mut i32, time_off: *mut f32) -> u8 {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                let clock = get::<DateTime>(t.g(g.clock));
                let (day, frac) = (days_since_year(&clock, 1970) as usize % DAYS, time_of_day_fraction(&clock));
                for ahead in 0..DAYS {
                    let state = SeasonDayState {
                        cycle_idx: get(t.g(g.active_cycle_idx)),
                        season_idx: get(t.g(g.active_season_idx)),
                        day_idx: ((day + ahead) % DAYS) as u32,
                    };
                    let pat = pattern(&t, &state);
                    let nearest = (0..usize::from(pat.count_b))
                        .filter(|&i| *pat.arr_b.add(i) as i32 == type_idx)
                        .map(|i| *pat.cum_times.add(i) - frac)
                        .min_by(|a, b| a.abs().total_cmp(&b.abs()));
                    if let Some(off) = nearest {
                        *day_off = state.day_idx as i32 - day as i32;
                        *time_off = if off.abs() < 0.01 { 0.0 } else { off };
                        return 1;
                    }
                }
            }
            0
        }

        /// title+0x237_0C10.
        extern "system" fn title_handoff(type_idx: i32, fallback: u8) {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                end_transition(&t);
                end_release(&t, get::<i32>(t.g(g.force_type_idx)) < 0);
                let (mut day_off, mut time_off) = (0, 0.0);
                if find_weather_in_season(&t, type_idx, &mut day_off, &mut time_off) != 0 {
                    let now = now_eval(&t);
                    let elsewhere = now.interp < 1.0 || now.next_type as i32 != type_idx;
                    if elsewhere && get::<i32>(t.g(g.hold_until_epoch_sec)) == 0 {
                        put(t.g(g.day_offset), day_off);
                        put(t.g(g.time_offset), time_off);
                    }
                    clear_forced();
                } else if fallback != 0 {
                    // (A type of the season picked at random: always the same one here.)
                    start_overtime(30, 45.0, 0);
                }
            }
        }

        extern "system" fn title_clear_persist() {
            let t = title();
            let force = unsafe { get::<i32>(t.g(t.w.globals.force_type_idx)) };
            if force >= 0 {
                handoff_to_dynamic(&t, force, 1);
            }
        }

        extern "system" fn title_reset(_: usize) -> i64 {
            0
        }

        /// title+0x237_0890. (The simulation's names are the numbers themselves.)
        extern "system" fn set_season(cycle: u32, season: u32) {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                put(t.g(g.active_cycle_idx), cycle);
                put(t.g(g.active_season_idx), season);
                put(t.g(g.day_offset), 0i32);
                put(t.g(g.time_offset), 0f32);
            }
        }

        /// title+0x237_0F50, with +0x237_0970 for the transition.
        extern "system" fn title_dynamic() {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                if get::<u8>(t.g(g.freeze_weather)) != 0 {
                    return;
                }
                let (prev, next) = (get::<i32>(t.g(g.script_trans_prev)), get::<i32>(t.g(g.script_trans_next)));
                let at = |field| t.g(g.script_trans_next + field);
                let mut moved = prev != -1 && next != -1;
                if moved {
                    let interp = get::<f32>(at(TRANS_INTERP));
                    if interp < 1.0 {
                        let gone = get::<f32>(at(TRANS_GONE)) + get::<f32>(t.g(g.frame_dt));
                        put(at(TRANS_GONE), gone);
                        let interp = (gone / get::<f32>(at(TRANS_SEC))).min(1.0).max(interp);
                        put(at(TRANS_INTERP), interp);
                        Shown { prev, next, interp }.write(&t);
                    } else {
                        let (mut day_off, mut time_off) = (0, 0.0);
                        let found = find_weather_in_season(&t, next, &mut day_off, &mut time_off);
                        assert_ne!(found, 0, "#{next} is of the season");
                        handoff_to_dynamic(&t, next, 0);
                        moved = false;
                    }
                }
                if !moved && get::<i32>(t.g(g.force_type_idx)) < 0 {
                    let now = now_eval(&t);
                    Shown { prev: now.prev_type as i32, next: now.next_type as i32, interp: now.interp }.write(&t);
                }
                let over = get::<i32>(t.g(g.override_type_idx));
                if over >= 0 {
                    show(&t, over);
                }
            }
        }

        /// title+0x237_1B40 (its second stage is the hook's).
        extern "system" fn title_overtime(allow: u8) -> u8 {
            let t = title();
            let g = &t.w.globals;
            unsafe {
                let over = get::<i32>(t.g(g.over_type_idx));
                let rem = get::<f32>(t.g(g.over_rem_ms)) - 1000.0 * get::<f32>(t.g(g.frame_dt));
                let part = (1.0 - rem / get::<f32>(t.g(g.over_dur_ms))).clamp(0.0, 1.0);
                put(t.g(g.over_rem_ms), rem);
                put(t.g(g.over_rem_ms) + 4, part);
                if part < 1.0 || allow == 0 {
                    return 0;
                }
                if get::<u8>(t.g(g.persist_after_over)) == 1 {
                    persist(&t, over);
                } else {
                    handoff_to_dynamic(&t, over, 0);
                }
                start_overtime(u32::MAX, 0.0, 1);
            }
            1
        }

        struct Sim {
            at: At,
            now: Instant,
            sky: Option<Vec<f32>>,
            /// The largest step of the sky from one frame to the next so far.
            worst: f32,
            _data: Vec<Box<[u64]>>,
            _one: MutexGuard<'static, ()>,
        }

        impl Drop for Sim {
            fn drop(&mut self) {
                BASE.set(0);
                STORY.set(0);
                ABRUPT.set(false);
                unsafe { VirtualFree(self.at.base as *mut _, 0, MEM_RELEASE) };
            }
        }

        #[test]
        fn restoring_weather_cancels_our_fade_and_leaves_script_transitions_alone() {
            let sim = Sim::new(1);
            let t = &sim.at;
            unsafe {
                start_fade(t, Fade { shown: Shown { prev: RAIN, next: SUNNY, interp: 0.2 }, last: true }, FADE_SEC);
                expect_schedule();
                assert!(our_fade(t).is_some());
                cancel_fade(t);
                assert_eq!(sim.read::<i32>(|g| g.script_trans_next), -1);
                assert_eq!(RELEASED.load(Ordering::Acquire), 0);
                sim.write(|g| g.script_trans_prev, RAIN);
                sim.write(|g| g.script_trans_next, SUNNY);
                cancel_fade(t);
                assert_eq!(sim.read::<i32>(|g| g.script_trans_next), SUNNY);
            }
        }

        fn keep(data: &mut Vec<Box<[u64]>>, words: Vec<u64>) -> u64 {
            let words = words.into_boxed_slice();
            let at = words.as_ptr() as u64;
            data.push(words);
            at
        }

        fn four(v: [u32; 4]) -> Vec<u64> {
            vec![u64::from(v[0]) | u64::from(v[1]) << 32, u64::from(v[2]) | u64::from(v[3]) << 32]
        }

        impl Sim {
            /// Winter 1 at noon of day `day` of 3, in free roam.
            fn new(day: i64) -> Self {
                static ONE: Mutex<()> = Mutex::new(());
                let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
                const IMAGE: usize = 0xABD_0000;
                let base = unsafe { VirtualAlloc(std::ptr::null(), IMAGE, MEM_RESERVE, PAGE_READWRITE) } as usize;
                assert_ne!(base, 0);
                BASE.set(base);
                let at = title();
                let (g, c) = (at.w.globals, at.w.calls);
                let commit = |rva: usize, protect| {
                    let page = unsafe { VirtualAlloc((base + rva) as *const _, 64, MEM_COMMIT, protect) };
                    assert!(!page.is_null(), "+{rva:#x}");
                };
                for rva in [
                    g.story_cond_slots,
                    g.script_mutex,
                    g.atmos_preset_mgr_ptr,
                    g.on_mission_flag,
                    g.clock_paused_flag,
                    g.clock,
                    g.frame_dt,
                    g.clock_time_scale,
                    g.type_count,
                    g.day_offset,
                ] {
                    commit(rva, PAGE_READWRITE);
                }
                for (rva, f) in [
                    (c.lock_mutex, nothing as *const () as usize),
                    (c.unlock_mutex, nothing as *const () as usize),
                    (c.condition_is_active, condition as *const () as usize),
                    (c.get_ms_per_game_min, ms_per_min as *const () as usize),
                    (c.eval_dynamic_at_date, eval as *const () as usize),
                    (c.set_weather_cycle_season, set_season as *const () as usize),
                    (c.clear_forced_weather, clear_forced as *const () as usize),
                    (c.start_overtime_weather, start_overtime as *const () as usize),
                    (c.find_segment_end_time, segment_end as *const () as usize),
                    (c.find_segment_start_time, segment_start as *const () as usize),
                    (c.get_time_scale_for_tod, time_scale as *const () as usize),
                    (c.frac_day_to_hms, to_hms as *const () as usize),
                    (c.diff_seconds, diff_seconds as *const () as usize),
                    (c.add_seconds, add_seconds as *const () as usize),
                    (c.add_days, add_days as *const () as usize),
                    (c.epoch_seconds, epoch_seconds as *const () as usize),
                    (c.days_since_year, days_since_year as *const () as usize),
                ] {
                    commit(rva, PAGE_EXECUTE_READWRITE);
                    // mov rax, f; jmp rax.
                    unsafe {
                        put(base + rva, [0x48u8, 0xB8]);
                        put(base + rva + 2, f);
                        put(base + rva + 10, [0xFFu8, 0xE0]);
                    }
                }
                for (original, f) in [
                    (&ORIG_CLEAR_WEATHER_PERSIST, title_clear_persist as *const () as usize),
                    (&ORIG_RESET_WEATHER_OVERRIDES, title_reset as *const () as usize),
                    (&ORIG_FIND_WEATHER_IN_SEASON, title_find as *const () as usize),
                    (&ORIG_HANDOFF_TO_DYNAMIC, title_handoff as *const () as usize),
                    (&ORIG_UPDATE_DYNAMIC, title_dynamic as *const () as usize),
                    (&ORIG_UPDATE_OVERTIME, title_overtime as *const () as usize),
                ] {
                    original.store(f, Ordering::Release);
                }

                // Four sets of two seasons. Season `s` has the types 30 + 4 s to 33 + 4 s for the
                // four parts of its days (the general ones are 20 to 23), each day from another on.
                let mut data = Vec::new();
                let times = keep(&mut data, four([0.25f32, 0.5, 0.75, 1.0].map(f32::to_bits)));
                let (mut patterns, mut sets) = (Vec::new(), Vec::new());
                for set in 0..4u32 {
                    let mut cycles = Vec::new();
                    for sub in 0..2 {
                        let mut days = [0; 4];
                        for (day, at) in days.iter_mut().enumerate().take(DAYS) {
                            *at = (patterns.len() / 10) as u32;
                            let part = |first: u32| std::array::from_fn(|i| first + (i + day) as u32 % 4);
                            let general = keep(&mut data, four(part(20)));
                            let own = keep(&mut data, four(part(30 + (set * 2 + sub) * 4)));
                            patterns.extend([0, 0, general, 4, own, 4, times, 4, 0, 0]);
                        }
                        cycles.extend([u64::from(sub), keep(&mut data, four(days)), DAYS as u64, 0, 0]);
                    }
                    sets.extend([u64::from(set), keep(&mut data, cycles), 2]);
                }
                let mut types = vec![0u64; TYPES * 7];
                for (i, kind) in [(SUNNY, 0x614A_1F91u64), (RAIN, 0x54A6_9840), (HURRICANE, 0x320D_0951)] {
                    types[i as usize * 7] = kind;
                }
                unsafe {
                    put(at.g(g.day_patterns_count), (patterns.len() / 10) as u16);
                    put(at.g(g.day_patterns_ptr), keep(&mut data, patterns));
                    put(at.g(g.weather_set_count), 4u16);
                    put(at.g(g.weather_sets_ptr), keep(&mut data, sets));
                    put(at.g(g.type_count), TYPES as u32);
                    put(at.g(g.types_ptr), keep(&mut data, types));
                    put(at.g(g.story_cond_slots), 1u32);
                    put(at.g(g.story_cond_table_ptr), 1usize);
                    put(at.g(g.transition_frac), 0.4f32);
                    put(at.g(g.frame_dt), DT);
                    put(at.g(g.clock_time_scale), 1f32);
                    put(at.g(g.clock), date((30 * 336 + day) * DAY_MS + DAY_MS / 2));
                    for rva in [
                        g.force_type_idx,
                        g.override_type_idx,
                        g.over_type_idx,
                        g.script_trans_prev,
                        g.script_trans_next,
                    ] {
                        put(at.g(rva), -1i32);
                    }
                }
                PENDING_SEASON_SYNC.store(true, Ordering::Release);
                EXPLICIT_OVER_CLEAR.store(-1, Ordering::Release);
                RELEASED.store(0, Ordering::Release);
                FADE.store(NO_FADE, Ordering::Release);
                *watchdog().lock().unwrap_or_else(|e| e.into_inner()) = WatchdogState::default();
                let mut sim = Self { at, now: Instant::now(), sky: None, worst: 0.0, _data: data, _one: one };
                sim.run(10.0);
                assert!(sim.worst <= SMOOTHEST, "the schedule alone: {}", sim.worst);
                assert!(sim.on_schedule(0));
                sim
            }

            fn read<T: Copy>(&self, rva: impl Fn(&larp_game::hooks::WeatherGlobals) -> usize) -> T {
                unsafe { get(self.at.g(rva(&self.at.w.globals))) }
            }

            fn write<T>(&self, rva: impl Fn(&larp_game::hooks::WeatherGlobals) -> usize, value: T) {
                unsafe { put(self.at.g(rva(&self.at.w.globals)), value) };
            }

            fn move_clock(&self, by: i64) {
                self.write(|g| g.clock, date(ms(&self.read(|g| g.clock)) + by));
            }

            fn frame(&mut self) {
                self.now += Duration::from_secs_f32(DT);
                self.move_clock(GAME_MS);
                update_dynamic(&self.at, self.now);
                let over = self.read::<i32>(|g| g.over_type_idx);
                if over == -1 {
                    let shown = unsafe { Shown::read(&self.at) };
                    self.see(shown, -1, 0.0);
                } else if update_overtime(&self.at, 1) != 0 {
                    // This frame still has the type that the change went to.
                    self.see(Shown::only(over), -1, 0.0);
                } else {
                    let shown = unsafe { Shown::read(&self.at) };
                    let part = unsafe { get(self.at.g(self.at.w.globals.over_rem_ms) + 4) };
                    self.see(shown, over, part);
                }
            }

            fn see(&mut self, shown: Shown, over: i32, part: f32) {
                let sky: Vec<f32> = (0..TYPES as i32)
                    .map(|i| shown.part(i) * (1.0 - part) + if i == over { part } else { 0.0 })
                    .collect();
                if let Some(old) = &self.sky {
                    let step = old.iter().zip(&sky).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                    self.worst = self.worst.max(step);
                }
                self.sky = Some(sky);
            }

            fn run(&mut self, sec: f32) {
                for _ in 0..(sec / DT).round() as usize {
                    self.frame();
                }
            }

            fn part(&self, type_idx: i32) -> f32 {
                self.sky.as_ref().map_or(0.0, |s| s[type_idx as usize])
            }

            /// Whether the schedule alone has the weather, with season `s`'s types.
            fn on_schedule(&self, s: i32) -> bool {
                let shown = unsafe { Shown::read(&self.at) };
                let own = 30 + 4 * s..34 + 4 * s;
                self.read::<i32>(|g| g.force_type_idx) < 0
                    && self.read::<i32>(|g| g.over_type_idx) == -1
                    && self.read::<i32>(|g| g.script_trans_next) == -1
                    && self.read::<u8>(|g| g.freeze_weather) == 0
                    && own.contains(&shown.prev)
                    && own.contains(&shown.next)
            }

            /// Locks a type by a script, and forgets the script's own cut to it.
            fn lock(&mut self, type_idx: i32) {
                persist(&self.at, type_idx);
                self.run(1.0);
                assert_eq!(self.part(type_idx), 1.0);
                self.worst = 0.0;
            }

            /// Within that time the schedule has the weather again, without a jump on the way.
            fn comes_back(&mut self, within: f32, season: i32, what: &str) {
                self.run(within);
                assert!(self.worst <= SMOOTHEST, "{what}: {} of the sky changed in one frame", self.worst);
                assert!(self.on_schedule(season), "{what}: not back on the schedule");
            }
        }

        #[test]
        fn a_lock_that_expires_fades_into_the_schedule() {
            // A general seasonal type and one from another season.
            for type_idx in [21, 39] {
                let mut sim = Sim::new(1);
                sim.lock(type_idx);
                sim.run(FREEROAM_TIMEOUT_SEC - 5.0);
                assert_eq!(sim.part(type_idx), 1.0, "#{type_idx} was let go too early");
                sim.comes_back(3.0 * FADE_SEC, 0, &format!("the lock on #{type_idx}"));
            }
        }

        #[test]
        fn the_watchdog_leaves_script_only_locks_alone_without_a_recent_mission() {
            for type_idx in [RAIN, SUNNY, HURRICANE] {
                let mut sim = Sim::new(1);
                sim.lock(type_idx);
                sim.run(FREEROAM_TIMEOUT_SEC + 3.0 * FADE_SEC);
                assert_eq!(sim.part(type_idx), 1.0);
                assert_eq!(sim.read::<i32>(|g| g.force_type_idx), type_idx);
            }
        }

        #[test]
        fn rain_left_by_a_mission_fades_and_is_gone_soon() {
            let mut sim = Sim::new(1);
            sim.write(|g| g.on_mission_flag, 1u8);
            sim.lock(RAIN);
            sim.run(60.0);
            assert_eq!(sim.part(RAIN), 1.0);
            sim.write(|g| g.on_mission_flag, 0u8);
            sim.run(POST_MISSION_GRACE_SEC + FADE_SEC / 2.0);
            assert!((0.2..0.8).contains(&sim.part(RAIN)), "half way there is half the rain: {}", sim.part(RAIN));
            sim.comes_back(FADE_SEC, 0, "after the mission");
            assert_eq!(sim.part(RAIN), 0.0);
        }

        #[test]
        fn explicitly_released_script_rain_fades_back_to_the_schedule() {
            fn rain(sim: &mut Sim) {
                start_overtime(RAIN as u32, 20.0, 0);
                sim.worst = 0.0;
                sim.run(19.0);
                assert!(sim.part(RAIN) > 0.9 && sim.worst < SMOOTHEST);
            }
            let mut sim = Sim::new(1);
            rain(&mut sim);
            clear_weather_persist(&sim.at);
            sim.comes_back(2.0 * FADE_SEC, 0, "a script's rain");
            // The same over a lock from before.
            sim.lock(SUNNY);
            rain(&mut sim);
            clear_weather_persist(&sim.at);
            sim.comes_back(2.0 * FADE_SEC, 0, "a script's rain over its sun");
            drop(sim);

            let mut sim = Sim::new(1);
            ABRUPT.set(true);
            rain(&mut sim);
            clear_weather_persist(&sim.at);
            sim.run(2.0);
            assert!(sim.worst > 0.9, "LARP_WEATHER_SMOOTH=0 is as it was: {}", sim.worst);
        }

        #[test]
        fn a_script_only_overtime_completion_preserves_its_weather() {
            let mut sim = Sim::new(1);
            start_overtime(RAIN as u32, 20.0, 0);
            sim.run(20.0 + 2.0 * FADE_SEC);
            assert_eq!(sim.part(RAIN), 1.0);
            assert_eq!(sim.read::<i32>(|g| g.force_type_idx), RAIN);
        }

        #[test]
        fn a_timed_release_starts_from_the_scripts_weather() {
            let mut sim = Sim::new(1);
            start_overtime(RAIN as u32, 20.0, 1);
            sim.write(|g| g.release_dur, 30f32);
            sim.write(|g| g.release_pending, 1u8);
            sim.worst = 0.0;
            sim.run(35.0);
            assert!((0.2..0.8).contains(&sim.part(RAIN)), "{}", sim.part(RAIN));
            sim.comes_back(60.0, 0, "a release over 30 s");
        }

        #[test]
        fn a_freeze_between_two_types_ends_in_a_fade() {
            let mut sim = Sim::new(1);
            sim.move_clock(DAY_MS / 4 - DAY_MS / 100);
            sim.run(200.0);
            let shown = unsafe { Shown::read(&sim.at) };
            assert!(shown.prev != shown.next && (0.05..0.95).contains(&shown.interp), "{shown:?}");
            sim.write(|g| g.freeze_weather, 1u8);
            // Meanwhile the schedule has gone on by half a day.
            sim.move_clock(DAY_MS / 2);
            sim.worst = 0.0;
            sim.comes_back(FREEROAM_TIMEOUT_SEC + 3.0 * FADE_SEC, 0, "a freeze");
        }

        #[test]
        fn a_reset_ends_in_a_fade() {
            let mut sim = Sim::new(1);
            let call = [0u64; 4];
            sim.lock(RAIN);
            reset_weather_overrides(&sim.at, call.as_ptr() as usize);
            sim.comes_back(2.0 * FADE_SEC, 0, "a reset");
            // And while a change that is to stay is under way.
            sim.lock(SUNNY);
            start_overtime(RAIN as u32, 20.0, 1);
            sim.run(10.0);
            reset_weather_overrides(&sim.at, call.as_ptr() as usize);
            sim.comes_back(10.0 + 2.0 * FADE_SEC, 0, "a reset in a change");
        }

        #[test]
        fn a_new_season_fades_in() {
            let spring = 0x63F7_F2EB;
            let mut sim = Sim::new(1);
            sim.worst = 0.0;
            STORY.set(spring);
            sim.comes_back(2.0 * FADE_SEC, 2, "the next season");
            drop(sim);

            let mut sim = Sim::new(1);
            ABRUPT.set(true);
            STORY.set(spring);
            sim.run(2.0);
            assert!(sim.worst > 0.9, "LARP_WEATHER_SMOOTH=0 is as it was: {}", sim.worst);
        }

        #[test]
        fn the_schedule_goes_over_its_end_without_a_jump() {
            // From the noon of the last day over midnight, where the first one follows, and on.
            let mut sim = Sim::new(2);
            sim.run((3 * DAY_MS / GAME_MS) as f32 * DT);
            assert!(sim.worst <= SMOOTHEST, "{}", sim.worst);
            assert!(sim.on_schedule(0));
            assert_eq!(sim.read::<f32>(|g| g.time_offset), 0.0, "nothing moved the schedule");
        }

        #[test]
        fn a_script_that_takes_the_weather_in_a_fade_has_it() {
            let mut sim = Sim::new(1);
            sim.lock(RAIN);
            unsafe { release_weather_lock_on_game_thread(&sim.at, "test") };
            sim.run(FADE_SEC / 2.0);
            assert!(unsafe { our_fade(&sim.at) }.is_some());
            persist(&sim.at, HURRICANE);
            sim.run(FADE_SEC);
            assert_eq!(sim.part(HURRICANE), 1.0);
            assert_eq!(unsafe { our_fade(&sim.at) }, None);
        }
    }
}
