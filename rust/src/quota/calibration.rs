//! Antigravity self-calibrating local shadow projection, burn-slope refinement,
//! rate-hierarchy enforcement, and cross-session anti-rollback quota merging.

use chrono::{DateTime, Utc};

use super::antigravity::StatuslineSnapshot;
use super::types::{
    valid_quota_reset_time, QuotaBucket, QuotaBurnContext, QuotaFamily,
    LONG_WINDOW_MIN_CALIB_DELTA_UNITS, LONG_WINDOW_MIN_CALIB_DROP_PCT,
    LONG_WINDOW_MIN_PROJ_SAMPLES, MAX_CALIB_PCT_PER_USD, MAX_LONG_WINDOW_PCT_PER_USD,
    MIN_CALIB_PCT_PER_USD, PROJECTION_DISPLAY_THRESHOLD_PCT, REBOUND_CONFIRM_MIN_SAMPLES,
    REBOUND_CONFIRM_SECS, REBOUND_MIN_JUMP_FRAC, REBOUND_STREAK_MAX_AGE_SECS,
    SHORT_WINDOW_MIN_CALIB_DELTA_UNITS, SHORT_WINDOW_MIN_CALIB_DROP_PCT, STATUSLINE_STALE_SECS,
    WINDOW_RATE_CAP_HEADROOM,
};

pub(crate) fn refine_pct_per_usd(
    prev_rate: Option<f64>,
    prev_samples: u32,
    sample_rate: f64,
    max_rate: f64,
) -> (Option<f64>, u32) {
    if !sample_rate.is_finite() || !(MIN_CALIB_PCT_PER_USD..=max_rate).contains(&sample_rate) {
        return (prev_rate, prev_samples);
    }
    match prev_rate.filter(|r| r.is_finite() && *r > 0.0) {
        None => (Some(sample_rate), prev_samples.saturating_add(1)),
        Some(prev) => {
            let ratio = sample_rate / prev;
            // Asymmetric outlier guard:
            // - Cross-device spend or lagging batch catch-up skews `sample_rate` UPWARD (`ratio > 4.0`),
            //   so reject extreme upward spikes once calibrated.
            // - A much LOWER `sample_rate` (`ratio < 0.2`) comes from real local spend that produced
            //   a small official drop — never hard-reject it (which caused an unbreakable high-slope
            //   deadlock); instead clamp the per-step downward pull to `0.2x` so true rates converge cleanly.
            if prev_samples >= 2 && ratio > 4.0 {
                return (Some(prev), prev_samples);
            }
            let effective_sample = if prev_samples >= 2 && ratio < 0.2 {
                (prev * 0.2).max(MIN_CALIB_PCT_PER_USD)
            } else {
                sample_rate
            };
            let alpha = if prev_samples < 3 { 0.45 } else { 0.25 };
            let blended = (prev * (1.0 - alpha) + effective_sample * alpha)
                .clamp(MIN_CALIB_PCT_PER_USD, max_rate);
            (Some(blended), prev_samples.saturating_add(1))
        }
    }
}

fn apply_window_burn_rate_cap(
    b: &mut QuotaBucket,
    now: DateTime<Utc>,
    burn_ctx: &QuotaBurnContext,
) {
    let Some(rate) = b.pct_per_usd.filter(|r| r.is_finite() && *r > 0.0) else {
        return;
    };
    let Some(rt) = valid_quota_reset_time(b).filter(|t| *t > now) else {
        return;
    };
    let Some(used_pct) = b.used_pct().filter(|u| *u >= 1.0) else {
        return;
    };
    let fam = b.family();
    if fam == QuotaFamily::Other {
        return;
    }
    let rem_secs = (rt - now).num_seconds().max(0);
    let win_secs = b.inferred_window_secs(Some(rem_secs));
    let win_start = rt - chrono::Duration::seconds(win_secs);
    let min_cap_units = if win_secs > 86_400 { 10.0 } else { 2.0 };
    let Some(known_units) = burn_ctx
        .known_in_window_burn(&b.id, fam, win_start)
        .filter(|u| *u >= min_cap_units)
    else {
        return;
    };
    let max_rate = b.max_calib_rate_at(now, now);
    let ceiling = ((used_pct / known_units) * WINDOW_RATE_CAP_HEADROOM)
        .clamp(MIN_CALIB_PCT_PER_USD, max_rate);
    if rate > ceiling {
        b.pct_per_usd = Some(ceiling);
        // Drop stale sample inertia so subsequent real samples converge rapidly.
        b.calib_samples = b.calib_samples.min(1);
    }
}

/// Enforces the physical invariant that within the same provider family (e.g. `Gemini`),
/// a longer quota window (`7d` / `30d`) cannot burn faster per dollar than a shorter window (`5h`).
fn enforce_family_window_rate_hierarchy(buckets: &mut [QuotaBucket], now: DateTime<Utc>) {
    for fam in [
        QuotaFamily::Gemini,
        QuotaFamily::ThirdParty,
        QuotaFamily::Argon,
    ] {
        let short_rate = buckets
            .iter()
            .filter(|b| !b.disabled && b.family() == fam && !b.is_long_window_at(now, now))
            .filter_map(|b| b.pct_per_usd.filter(|r| r.is_finite() && *r > 0.0))
            .reduce(f64::min);
        let Some(sr) = short_rate else {
            continue;
        };
        for b in buckets.iter_mut() {
            if b.disabled || b.family() != fam || !b.is_long_window_at(now, now) {
                continue;
            }
            if let Some(lr) = b.pct_per_usd {
                if lr > sr * 1.05 {
                    // Clearly poisoned long-window slope: wipe so it recalibrates cleanly.
                    b.pct_per_usd = None;
                    b.calib_samples = 0;
                } else if lr > sr {
                    b.pct_per_usd = Some(sr);
                }
            }
        }
    }
}

fn try_cold_start_rate(
    b: &QuotaBucket,
    now: DateTime<Utc>,
    burn_ctx: Option<&QuotaBurnContext>,
) -> Option<f64> {
    let ctx = burn_ctx?;
    if valid_quota_reset_time(b).is_none() {
        return None;
    }
    let rem_secs = b.live_remaining_secs(now, now);
    // Only cold-start from short windows (5h / 24h) where local transcripts cover the full window.
    if b.inferred_window_secs(rem_secs) > 86_400 {
        return None;
    }
    let used_pct = b.used_pct()?;
    if used_pct < 3.0 {
        return None;
    }
    let win_units = ctx.window_burn(&b.id)?;
    if !win_units.is_finite() || win_units < 0.5 {
        return None;
    }
    let rate = used_pct / win_units;
    (MIN_CALIB_PCT_PER_USD..=MAX_CALIB_PCT_PER_USD)
        .contains(&rate)
        .then_some(rate)
}

/// Applies ephemeral live local quota projection on top of official anchor values
/// without mutating official `remaining_fraction`.
pub(crate) fn apply_local_projection_to_buckets<F>(
    buckets: &mut [QuotaBucket],
    captured_at_utc: DateTime<Utc>,
    query_cum_from_day: F,
    now_utc: DateTime<Utc>,
) where
    F: Fn(&str, QuotaFamily) -> Option<f64>,
{
    let short_rate_for_family =
        |buckets: &[QuotaBucket], fam: QuotaFamily, cap_at: DateTime<Utc>| -> Option<f64> {
            if fam == QuotaFamily::Other {
                return None;
            }
            buckets
                .iter()
                .filter(|b| !b.disabled && b.family() == fam && !b.is_long_window_at(cap_at, now_utc))
                .filter_map(|b| b.pct_per_usd.filter(|r| r.is_finite() && *r > 0.0))
                .reduce(f64::min)
        };
    let cap_at = captured_at_utc;
    let short_gemini = short_rate_for_family(buckets, QuotaFamily::Gemini, cap_at);
    let short_3p = short_rate_for_family(buckets, QuotaFamily::ThirdParty, cap_at);
    let short_argon = short_rate_for_family(buckets, QuotaFamily::Argon, cap_at);

    for b in buckets.iter_mut() {
        b.projected_remaining_fraction = None;
        b.delta_units_since_anchor = 0.0;
        if b.disabled {
            continue;
        }
        let Some(official_frac) = b.remaining_fraction else {
            continue;
        };
        if valid_quota_reset_time(b).is_some_and(|rt| rt <= now_utc) {
            continue;
        }
        let fam = b.family();
        if fam == QuotaFamily::Other {
            continue;
        }
        let (Some(day_key), Some(anchor_units)) = (b.anchor_day_key.as_deref(), b.anchor_day_units)
        else {
            continue;
        };
        let Some(cum_units) = query_cum_from_day(day_key, fam) else {
            continue;
        };
        let delta = (cum_units - anchor_units).max(0.0);
        b.delta_units_since_anchor = delta;
        if official_frac <= 0.0005 {
            continue;
        }
        let is_long = b.is_long_window_at(cap_at, now_utc);
        if is_long && b.calib_samples < LONG_WINDOW_MIN_PROJ_SAMPLES {
            continue;
        }
        let max_rate = b.max_calib_rate_at(cap_at, now_utc);
        if let Some(mut rate) = b
            .pct_per_usd
            .filter(|r| r.is_finite() && (MIN_CALIB_PCT_PER_USD..=max_rate).contains(r))
        {
            if is_long {
                let fam_short = match fam {
                    QuotaFamily::Gemini => short_gemini,
                    QuotaFamily::ThirdParty => short_3p,
                    QuotaFamily::Argon => short_argon,
                    QuotaFamily::Other => None,
                };
                if let Some(sr) = fam_short {
                    // Reject clearly poisoned legacy long-window slopes that exceed same-family short window.
                    if rate > sr * 1.05 {
                        continue;
                    }
                    rate = rate.min(sr);
                }
            }
            let est_drop_pct = delta * rate;
            if est_drop_pct >= PROJECTION_DISPLAY_THRESHOLD_PCT {
                let proj = (official_frac - est_drop_pct / 100.0).clamp(0.0, official_frac);
                b.projected_remaining_fraction = Some(proj);
            }
        }
    }
}

/// Merges account-shared quota buckets from an on-disk `existing` snapshot into `incoming`
/// (anti-rollback across concurrent sessions) while preserving true official observation anchors
/// and online-calibrating each bucket's `pct_per_usd` slope from local Antigravity burn units.
///
/// Session-local fields (`model_display`, `agent_state`, `context_used_pct`, `official_cost_usd`)
/// always come from `incoming`.
pub fn merge_statusline_quota_with_burn(
    incoming: &StatuslineSnapshot,
    existing: Option<&StatuslineSnapshot>,
    burn_ctx: Option<&QuotaBurnContext>,
) -> StatuslineSnapshot {
    let mut merged = incoming.clone();
    let now = incoming.captured_at_utc;

    let plan_compatible = existing.is_some_and(|ex| {
        incoming.plan_tier.is_empty()
            || ex.plan_tier.is_empty()
            || incoming.plan_tier.eq_ignore_ascii_case(&ex.plan_tier)
    });
    let compat_existing = existing.filter(|_| plan_compatible);
    let existing_fresh = compat_existing
        .is_some_and(|ex| (now - ex.captured_at_utc).num_seconds() <= STATUSLINE_STALE_SECS);

    // If the incoming session has not received quota buckets yet (e.g., startup redraw),
    // inherit non-expired buckets from `existing` while keeping `existing.captured_at_utc`.
    if merged.buckets.is_empty() {
        if let Some(ex) = compat_existing.filter(|_| existing_fresh) {
            if !ex.buckets.is_empty() {
                let mut inherited = Vec::with_capacity(ex.buckets.len());
                for eb in &ex.buckets {
                    if let Some(rt) = valid_quota_reset_time(eb) {
                        if rt <= now {
                            continue;
                        }
                    }
                    let mut b = eb.clone();
                    if let Some(rem) = eb.live_remaining_secs(ex.captured_at_utc, now) {
                        b.reset_in_seconds = Some(rem);
                    }
                    inherited.push(b);
                }
                if !inherited.is_empty() {
                    merged.buckets = inherited;
                    merged.captured_at_utc = ex.captured_at_utc;
                }
            }
        }
        return merged;
    }

    // Snapshot-level freshness proof across all buckets returned in the same official RPC:
    // - `incoming_has_older_window`: any sibling bucket lags behind an active window in `existing`
    //   (proves `incoming` is from a stale/dormant terminal and must never confirm an upward rebound).
    // - `incoming_strictly_fresher`: at least one bucket strictly advanced past `existing`
    //   (new future reset cycle or strictly lower remaining quota in the same active window).
    let mut incoming_strictly_fresher = false;
    let mut incoming_has_older_window = false;
    if let Some(ex) = compat_existing {
        for ib in &merged.buckets {
            if ib.disabled {
                continue;
            }
            let Some(eb) = ex
                .buckets
                .iter()
                .find(|b| !b.disabled && b.id.eq_ignore_ascii_case(&ib.id))
            else {
                continue;
            };
            let ib_reset = valid_quota_reset_time(ib);
            let eb_reset = valid_quota_reset_time(eb);
            let eb_expired = eb_reset.is_some_and(|t| t <= now);

            match (ib_reset, eb_reset) {
                (Some(ir), Some(er)) => {
                    let diff_secs = (er - ir).num_seconds();
                    if !eb_expired && diff_secs > 180 {
                        incoming_has_older_window = true;
                    } else if ir > now && -diff_secs > 180 {
                        incoming_strictly_fresher = true;
                    } else if !eb_expired && diff_secs.abs() <= 180 {
                        if let (Some(ib_rem), Some(eb_rem)) =
                            (ib.remaining_fraction, eb.remaining_fraction)
                        {
                            if ib_rem < eb_rem - 0.0005 {
                                incoming_strictly_fresher = true;
                            }
                        }
                    }
                }
                (None, Some(_er)) if !eb_expired => {
                    if let (Some(ib_rem), Some(eb_rem)) =
                        (ib.remaining_fraction, eb.remaining_fraction)
                    {
                        if eb_rem < ib_rem - 0.0005 {
                            incoming_has_older_window = true;
                        }
                    }
                }
                (Some(ir), None) if ir > now => {
                    if let (Some(ib_rem), Some(eb_rem)) =
                        (ib.remaining_fraction, eb.remaining_fraction)
                    {
                        if ib_rem < eb_rem - 0.0005 {
                            incoming_strictly_fresher = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    for ib in &mut merged.buckets {
        if ib.disabled {
            continue;
        }
        let fam = ib.family();
        let eb_opt = compat_existing.and_then(|ex| {
            ex.buckets
                .iter()
                .find(|b| !b.disabled && b.id.eq_ignore_ascii_case(&ib.id))
                .map(|b| (ex, b))
        });

        let Some(ib_rem) = ib.remaining_fraction else {
            continue;
        };

        let mut handled_with_eb = false;
        if let Some((ex, eb)) = eb_opt {
            // Always carry forward previously learned burn slope across idle gaps & window rollovers
            // within the same plan tier.
            if eb.pct_per_usd.is_some() {
                ib.pct_per_usd = eb.pct_per_usd;
                ib.calib_samples = eb.calib_samples;
            }

            if let Some(eb_rem) = eb.remaining_fraction {
                let ib_reset = valid_quota_reset_time(ib);
                let eb_reset = valid_quota_reset_time(eb);
                let eb_expired = eb_reset.is_some_and(|t| t <= now);

                if !eb_expired {
                    let (same_window, adopt_eb) = match (ib_reset, eb_reset) {
                        (Some(ir), Some(er)) => {
                            let diff_secs = (er - ir).num_seconds();
                            if diff_secs.abs() <= 180 {
                                // Same active non-expired reset window: quota only decreases
                                // monotonically until reset, even if `existing` was saved >10m ago
                                // (prevents waking a dormant terminal from rolling weekly quota back).
                                (true, eb_rem < ib_rem - 0.0005)
                            } else if diff_secs > 180
                                && ir <= now + chrono::Duration::seconds(60)
                            {
                                // `incoming` still holds an expired previous window while `existing`
                                // already rotated into a still-active future window.
                                (false, true)
                            } else {
                                (false, false)
                            }
                        }
                        (None, Some(_er)) => {
                            // `incoming` still shows an untouched idle window (e.g. 1970-01-01 @ 100%)
                            // while another session has already activated a non-expired future window.
                            (false, eb_rem < ib_rem - 0.0005)
                        }
                        (None, None) => {
                            // Legacy/countdown-only payloads without explicit RFC3339 reset timestamps.
                            if (now - ex.captured_at_utc).num_seconds() <= 300 {
                                match (
                                    ib.live_remaining_secs(now, now),
                                    eb.live_remaining_secs(ex.captured_at_utc, now),
                                ) {
                                    (Some(ir_s), Some(er_s))
                                        if er_s > 0 && (er_s - ir_s).abs() <= 180 =>
                                    {
                                        (true, existing_fresh && eb_rem < ib_rem - 0.0005)
                                    }
                                    _ => (false, false),
                                }
                            } else {
                                (false, false)
                            }
                        }
                        (Some(_), None) => (false, false),
                    };

                    // Server-side quota restoration / ceiling-bump escape hatch:
                    // Within the same reset window, anti-rollback blocks dormant terminals from
                    // reverting consumed quota, EXCEPT when:
                    //  1) Another bucket in this exact same RPC strictly advanced past `existing`
                    //     and no bucket lagged behind (instant confirmation on >= +1% jump), OR
                    //  2) Unbroken higher readings persist for >= REBOUND_CONFIRM_SECS across
                    //     >= REBOUND_CONFIRM_MIN_SAMPLES (covering 1+ full `agy` quota poll cycle)
                    //     without any lagging sibling window.
                    let is_same_window_rebound = same_window
                        && !incoming_has_older_window
                        && ib_rem >= eb_rem + REBOUND_MIN_JUMP_FRAC;
                    let mut confirmed_rebound = false;
                    let mut next_rebound_since: Option<DateTime<Utc>> = None;
                    let mut next_rebound_count: u8 = 0;

                    if adopt_eb {
                        if is_same_window_rebound {
                            if incoming_strictly_fresher {
                                confirmed_rebound = true;
                            } else {
                                match eb.rebound_since_utc {
                                    Some(since) if eb.rebound_count > 0 => {
                                        let elapsed = (now - since).num_seconds();
                                        if (0..=REBOUND_STREAK_MAX_AGE_SECS).contains(&elapsed) {
                                            let count = eb
                                                .rebound_count
                                                .saturating_add(1)
                                                .min(REBOUND_CONFIRM_MIN_SAMPLES);
                                            if elapsed >= REBOUND_CONFIRM_SECS
                                                && count >= REBOUND_CONFIRM_MIN_SAMPLES
                                            {
                                                confirmed_rebound = true;
                                            } else {
                                                next_rebound_since = Some(since);
                                                next_rebound_count = count;
                                            }
                                        } else {
                                            next_rebound_since = Some(now);
                                            next_rebound_count = 1;
                                        }
                                    }
                                    _ => {
                                        next_rebound_since = Some(now);
                                        next_rebound_count = 1;
                                    }
                                }
                            }
                        } else if incoming_has_older_window {
                            // Ignore proven-stale dormant snapshots without resetting an ongoing
                            // live rebound streak.
                            next_rebound_since = eb.rebound_since_utc;
                            next_rebound_count = eb.rebound_count;
                        }
                    }

                    if adopt_eb && confirmed_rebound {
                        // Server restored or bumped this pool's quota within the same reset window:
                        // drop pre-bump slope inertia and let `!handled_with_eb` seed a clean anchor.
                        ib.pct_per_usd = None;
                        ib.calib_samples = 0;
                        ib.rebound_since_utc = None;
                        ib.rebound_count = 0;
                    } else if adopt_eb {
                        ib.remaining_fraction = eb.remaining_fraction;
                        ib.remaining_amount = eb.remaining_amount;
                        ib.reset_time_utc = eb.reset_time_utc;
                        ib.reset_in_seconds = eb.live_remaining_secs(ex.captured_at_utc, now);
                        ib.observed_at_utc = eb.observed_at_utc.or(Some(ex.captured_at_utc));
                        ib.anchor_day_key = eb.anchor_day_key.clone();
                        ib.anchor_day_units = eb.anchor_day_units;
                        ib.calib_ref_fraction = eb.calib_ref_fraction;
                        ib.calib_ref_day_key = eb.calib_ref_day_key.clone();
                        ib.calib_ref_day_units = eb.calib_ref_day_units;
                        ib.rebound_since_utc = next_rebound_since;
                        ib.rebound_count = next_rebound_count;
                        handled_with_eb = true;
                    } else if same_window && (ib_rem - eb_rem).abs() <= 0.0005 {
                        // Official value did NOT change: keep the lower fraction (suppress sub-0.05%
                        // upward jitter) and keep both live anchor and calibration baseline untouched
                        // so redraws never hide quota staleness or reset local burn projection.
                        ib.remaining_fraction = Some(ib_rem.min(eb_rem));
                        ib.observed_at_utc = eb.observed_at_utc.or(Some(ex.captured_at_utc));
                        ib.anchor_day_key = eb.anchor_day_key.clone();
                        ib.anchor_day_units = eb.anchor_day_units;
                        ib.rebound_since_utc = None;
                        ib.rebound_count = 0;
                        if ib.anchor_day_key.is_none() {
                            if let Some(ctx) = burn_ctx {
                                if fam != QuotaFamily::Other && !ctx.today_key.is_empty() {
                                    ib.anchor_day_key = Some(ctx.today_key.clone());
                                    ib.anchor_day_units = Some(ctx.today_burn.get(fam));
                                }
                            }
                        }
                        if eb.calib_ref_fraction.is_some()
                            && eb.calib_ref_day_key.is_some()
                            && eb.calib_ref_day_units.is_some()
                        {
                            ib.calib_ref_fraction = eb.calib_ref_fraction;
                            ib.calib_ref_day_key = eb.calib_ref_day_key.clone();
                            ib.calib_ref_day_units = eb.calib_ref_day_units;
                        } else if ib.anchor_day_key.is_some() && ib.anchor_day_units.is_some() {
                            ib.calib_ref_fraction = ib.remaining_fraction;
                            ib.calib_ref_day_key = ib.anchor_day_key.clone();
                            ib.calib_ref_day_units = ib.anchor_day_units;
                        }
                        if ib.pct_per_usd.is_none() {
                            ib.pct_per_usd = try_cold_start_rate(ib, now, burn_ctx);
                        }
                        handled_with_eb = true;
                    } else if same_window && ib_rem < eb_rem - 0.0005 {
                        // Official quota genuinely dropped within the same window:
                        // decouple calibration interval baseline (`calib_ref_*`) from the live
                        // projection anchor (`anchor_day_*`) so sub-threshold batch ticks never
                        // drop accumulated local spend before the server catches up.
                        let is_long_window = ib.is_long_window_at(now, now);
                        let (min_drop_pct, min_delta_units, max_rate) = if is_long_window {
                            (
                                LONG_WINDOW_MIN_CALIB_DROP_PCT,
                                LONG_WINDOW_MIN_CALIB_DELTA_UNITS,
                                MAX_LONG_WINDOW_PCT_PER_USD,
                            )
                        } else {
                            (
                                SHORT_WINDOW_MIN_CALIB_DROP_PCT,
                                SHORT_WINDOW_MIN_CALIB_DELTA_UNITS,
                                MAX_CALIB_PCT_PER_USD,
                            )
                        };
                        let ref_frac = eb.calib_ref_fraction.unwrap_or(eb_rem);
                        let ref_day = eb
                            .calib_ref_day_key
                            .as_deref()
                            .or(eb.anchor_day_key.as_deref());
                        let ref_units = eb.calib_ref_day_units.or(eb.anchor_day_units);
                        let calib_drop_pct = (ref_frac - ib_rem) * 100.0;
                        let mut advance_calib_ref = false;

                        if let (Some(ctx), Some(prev_day), Some(prev_units)) =
                            (burn_ctx, ref_day, ref_units)
                        {
                            if let Some(cum) = ctx.query_since_day(prev_day, fam) {
                                let delta_units = (cum - prev_units).max(0.0);
                                if calib_drop_pct >= min_drop_pct {
                                    if delta_units >= min_delta_units {
                                        let sample_rate = calib_drop_pct / delta_units;
                                        let (new_rate, new_samples) = refine_pct_per_usd(
                                            ib.pct_per_usd,
                                            ib.calib_samples,
                                            sample_rate,
                                            max_rate,
                                        );
                                        ib.pct_per_usd = new_rate;
                                        ib.calib_samples = new_samples;
                                    }
                                    // Either calibrated cleanly or saw a large drop with negligible local spend
                                    // (e.g. cross-device usage): advance baseline so unattributable spend
                                    // does not bleed into the next calibration interval.
                                    advance_calib_ref = true;
                                }
                            } else {
                                // Calibration baseline fell outside the lookback horizon; re-seed cleanly.
                                advance_calib_ref = true;
                            }
                        } else {
                            advance_calib_ref = true;
                        }

                        if ib.pct_per_usd.is_none() {
                            ib.pct_per_usd = try_cold_start_rate(ib, now, burn_ctx);
                        }
                        ib.observed_at_utc = Some(now);
                        if let Some(ctx) = burn_ctx {
                            if fam != QuotaFamily::Other && !ctx.today_key.is_empty() {
                                ib.anchor_day_key = Some(ctx.today_key.clone());
                                ib.anchor_day_units = Some(ctx.today_burn.get(fam));
                            }
                        }
                        if advance_calib_ref {
                            if ib.anchor_day_key.is_some() && ib.anchor_day_units.is_some() {
                                ib.calib_ref_fraction = Some(ib_rem);
                                ib.calib_ref_day_key = ib.anchor_day_key.clone();
                                ib.calib_ref_day_units = ib.anchor_day_units;
                            } else {
                                ib.calib_ref_fraction = None;
                                ib.calib_ref_day_key = None;
                                ib.calib_ref_day_units = None;
                            }
                        } else {
                            ib.calib_ref_fraction = Some(ref_frac);
                            ib.calib_ref_day_key = ref_day.map(str::to_string);
                            ib.calib_ref_day_units = ref_units;
                        }
                        ib.rebound_since_utc = None;
                        ib.rebound_count = 0;
                        handled_with_eb = true;
                    }
                }
            }
        }

        if !handled_with_eb {
            // First-seen bucket, window rollover, confirmed server-side rebound, or expired disk
            // state: seed a fresh anchor (preserving any carried-over `pct_per_usd`, or
            // cold-starting from current short window).
            ib.rebound_since_utc = None;
            ib.rebound_count = 0;
            if ib.observed_at_utc.is_none() {
                ib.observed_at_utc = Some(now);
            }
            if let Some(ctx) = burn_ctx {
                if fam != QuotaFamily::Other && !ctx.today_key.is_empty() {
                    ib.anchor_day_key = Some(ctx.today_key.clone());
                    ib.anchor_day_units = Some(ctx.today_burn.get(fam));
                }
            }
            if ib.anchor_day_key.is_some() && ib.anchor_day_units.is_some() {
                ib.calib_ref_fraction = ib.remaining_fraction;
                ib.calib_ref_day_key = ib.anchor_day_key.clone();
                ib.calib_ref_day_units = ib.anchor_day_units;
            }
            if ib.pct_per_usd.is_none() {
                ib.pct_per_usd = try_cold_start_rate(ib, now, burn_ctx);
            }
        }
    }

    // 1) Wipe clearly poisoned long-window slopes (> same-family short window) before window capping
    //    so a corrupted weekly rate starts fresh instead of keeping an artificial ceiling prior.
    enforce_family_window_rate_hierarchy(&mut merged.buckets, now);
    // 2) Bound any remaining over-estimated slopes by actual in-window cumulative burn.
    if let Some(ctx) = burn_ctx {
        for ib in &mut merged.buckets {
            if !ib.disabled {
                apply_window_burn_rate_cap(ib, now, ctx);
            }
        }
    }
    // 3) Re-verify hierarchy in case step 2 lowered a short-window slope below a long-window slope.
    enforce_family_window_rate_hierarchy(&mut merged.buckets, now);

    merged
}

/// Merges account-shared quota buckets from a recent on-disk `existing` snapshot into `incoming`
/// so an idle `agy` session refreshing its status line never rolls back fresher quota consumed by
/// another concurrent session (and immediately reflects that fresher quota in its own bar).
///
/// Session-local fields (`model_display`, `agent_state`, `context_used_pct`, `official_cost_usd`)
/// always come from `incoming`.
pub fn merge_statusline_quota(
    incoming: &StatuslineSnapshot,
    existing: &StatuslineSnapshot,
) -> StatuslineSnapshot {
    merge_statusline_quota_with_burn(incoming, Some(existing), None)
}
