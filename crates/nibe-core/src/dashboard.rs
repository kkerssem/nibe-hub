//! Queries behind the web dashboard that the generic `series` and `cop` tables don't cover:
//! the pump's hourly energy log summed per bucket, and defrost and compressor-stop events.

use crate::analysis::{coverage, segments, Coverage};
use crate::db::Reader;
use crate::loxone::METER_ENERGY;
use crate::series::{counter_increase, round, stat, value_at, Seg};
use crate::timeutil::{bucket_edges, fmt_ts, Bucket, MAX_BUCKETS};
use crate::wellknown as wk;
use anyhow::{bail, Result};
use chrono_tz::Tz;
use serde_json::{json, Value};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 3_600_000;

/// Energy-log points: each holds the energy of the hour that just ended. The pump updates them
/// shortly after the hour (around hh:01), so the value for hour `[h, h+1)` is read at `h+1:30`.
const LOG_POINTS: [(&str, i64); 6] = [
    ("heat_heating_kwh", wk::LOG_PRODUCED_HEATING_KWH),
    ("heat_hotwater_kwh", wk::LOG_PRODUCED_HOTWATER_KWH),
    ("used_heating_kwh", wk::LOG_USED_HEATING_KWH),
    ("used_hotwater_kwh", wk::LOG_USED_HOTWATER_KWH),
    ("used_add_heating_kwh", wk::LOG_USED_ADD_HEATING_KWH),
    ("used_add_hotwater_kwh", wk::LOG_USED_ADD_HOTWATER_KWH),
];
const LOG_READ_DELAY: i64 = 30 * MINUTE;

fn opt(v: Option<f64>) -> Value {
    v.map(|x| json!(round(x))).unwrap_or(Value::Null)
}

/// Sums of the hourly energy log per bucket (1h or longer), with the number of hours that had
/// a log value and the average outdoor temperature.
pub fn energy_table(reader: &Reader, tz: Tz, from: i64, to: i64, bucket: Bucket) -> Result<Value> {
    let edges = match bucket {
        Bucket::Raw => bail!("choose a bucket of 1h or longer"),
        Bucket::Fixed(ms) if ms < HOUR => bail!("choose a bucket of 1h or longer"),
        b => bucket_edges(from, to, b, tz)?,
    };
    if edges.len() > MAX_BUCKETS {
        bail!("too many buckets");
    }
    let first_hour = from.div_euclid(HOUR) * HOUR;
    let read_to = to + HOUR + LOG_READ_DELAY + MINUTE;
    let cov = coverage(reader, first_hour, read_to)?;
    let mut logs = Vec::new();
    for (_, id) in LOG_POINTS {
        let info = reader
            .point(id)?
            .ok_or_else(|| anyhow::anyhow!("energy-log point {id} is missing from the catalogue"))?;
        logs.push(segments(reader, &info, first_hour, read_to, &cov)?);
    }
    let out = load(reader, wk::OUTDOOR_BT1, from, to, &cov)?;
    let meter = load(reader, METER_ENERGY, first_hour, to, &cov)?;
    let counter = load(reader, wk::LIFETIME_CONSUMPTION_KWH, first_hour, to, &cov)?;

    let n = LOG_POINTS.len();
    let mut sums = vec![vec![0.0f64; n]; edges.len()];
    let mut hours = vec![0u32; edges.len()];
    let mut measured = vec![0.0f64; edges.len()];
    let mut measured_hours = vec![0u32; edges.len()];
    let mut counted = vec![0.0f64; edges.len()];
    let mut counted_hours = vec![0u32; edges.len()];
    // increase of a counter over the hour, when it covers (nearly) all of it
    let hour_increase = |segs: &Option<Vec<Seg>>, h: i64| {
        segs.as_ref()
            .filter(|s| stat(s, h, h + HOUR).covered_ms as f64 >= 0.9 * HOUR as f64)
            .and_then(|s| counter_increase(s, h, h + HOUR))
            .map(|(inc, _)| inc)
    };
    let mut h = first_hour;
    while h < to {
        let read_at = h + HOUR + LOG_READ_DELAY;
        let vals: Vec<Option<f64>> = logs.iter().map(|s| value_at(s, read_at)).collect();
        if vals.iter().all(Option::is_some) {
            let b = edges.partition_point(|e| e.1 <= h).min(edges.len() - 1);
            for (i, v) in vals.iter().enumerate() {
                sums[b][i] += v.unwrap_or(0.0);
            }
            hours[b] += 1;
            // the independent meter over the same hour, else the pump's consumption counter
            if let Some(inc) = hour_increase(&meter, h) {
                measured[b] += inc;
                measured_hours[b] += 1;
            } else if let Some(inc) = hour_increase(&counter, h) {
                counted[b] += inc;
                counted_hours[b] += 1;
            }
        }
        h += HOUR;
    }

    let mut columns = vec!["time", "hours"];
    columns.extend(LOG_POINTS.iter().map(|(name, _)| *name));
    columns.extend(["measured_kwh", "measured_hours", "counter_kwh", "counter_hours", "outdoor_avg_c"]);
    let mut rows = Vec::new();
    for (i, e) in edges.iter().enumerate() {
        let (b0, b1) = (e.0.max(from), e.1.min(to));
        let outdoor = out.as_ref().and_then(|s| {
            let st = stat(s, b0, b1);
            (st.covered_ms > 0).then(|| st.integral / st.covered_ms as f64)
        });
        if rows.is_empty() && hours[i] == 0 && outdoor.is_none() {
            continue; // before the start of the history
        }
        let mut row = vec![json!(fmt_ts(e.0, tz)), json!(hours[i])];
        for v in &sums[i] {
            row.push(if hours[i] > 0 { json!(round(*v)) } else { Value::Null });
        }
        row.push(if measured_hours[i] > 0 { json!(round(measured[i])) } else { Value::Null });
        row.push(json!(measured_hours[i]));
        row.push(if counted_hours[i] > 0 { json!(round(counted[i])) } else { Value::Null });
        row.push(json!(counted_hours[i]));
        row.push(opt(outdoor));
        rows.push(Value::Array(row));
    }
    Ok(json!({
        "timezone": tz.name(), "bucket": bucket.label(), "columns": columns, "rows": rows,
        "notes": [
            "Sums of the pump's hourly energy log (points 25154/25155 produced, 25158/25159 used, 25162/25163 used by the additional heater). Each hour is counted in the bucket in which it starts.",
            "hours = the number of hours in the bucket with a log value; the hour that is still running has none yet.",
            "Used energy is the whole unit (compressor, fans, pumps), as booked by the pump per purpose.",
            "measured_kwh = increase of the independent kWh meter (point -4) over the measured_hours of those hours that it covered; empty without a meter. The pump's own used energy reads about 10% low against it.",
            "counter_kwh = increase of the pump's total consumption counter (point 28393) over the counter_hours that the meter did not cover. It agrees with the meter within about 1%, but counts in steps of 0.1 kWh: over a single hour that is up to 20%, summed over consecutive hours the steps cancel out.",
        ],
    }))
}

fn load(reader: &Reader, id: i64, from: i64, to: i64, cov: &Coverage) -> Result<Option<Vec<Seg>>> {
    Ok(match reader.point(id)? {
        Some(info) => Some(segments(reader, &info, from, to, cov)?),
        None => None,
    })
}

/// Intervals in which `segs` holds a value for which `active` is true, merged when adjacent.
fn intervals(segs: &[Seg], active: impl Fn(f64) -> bool) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for s in segs.iter().filter(|s| active(s.v)) {
        match out.last_mut() {
            Some(last) if s.start - last.1 <= 3 * MINUTE => last.1 = s.end,
            _ => out.push((s.start, s.end)),
        }
    }
    out
}

fn is_defrost_mode(v: f64) -> bool {
    [120.0, 140.0, 160.0].contains(&v)
}

/// How far back the event analysis looks for the defrost and compressor start before the range.
const LOOKBACK: i64 = 3 * 24 * HOUR;
/// The first minutes after a defrost are left out of the frost load and the reduction baseline.
const AFTER_DEFROST: i64 = 10 * MINUTE;
/// A stop with degree minutes below this while the house still asks for heat counts as forced.
pub const FORCED_STOP_DM: f64 = -30.0;

/// Defrosts and compressor stops that start in `[from, to)`.
///
/// Defrost (point 3126 = 1): duration, hours since the end of the previous one, BT21 average and
/// minimum, average compressor frequency and the frost load (K·h of BT21 below 0 °C while the
/// compressor ran, from 10 minutes after the previous defrost), the airflow reduction (point 1791)
/// at the start and its lowest value 15–60 minutes after the previous defrost, and whether the
/// reversing valve was on hot water.
///
/// Compressor stops (point 1973 going from 1 to 0): kind `defrost`, `hot water`, `forced`
/// (degree minutes still below -30) or `satisfied`, hours since the compressor started, degree
/// minutes at the stop and the minutes until the next start.
pub fn events(reader: &Reader, tz: Tz, from: i64, to: i64) -> Result<Value> {
    if to <= from {
        bail!("`to` must be after `from`");
    }
    let start = from - LOOKBACK;
    let cov = coverage(reader, start, to)?;
    let get = |id: i64| -> Result<Vec<Seg>> { Ok(load(reader, id, start, to, &cov)?.unwrap_or_default()) };
    let defrost = get(wk::DEFROST_ACTIVE)?;
    let mode = get(wk::OPERATING_MODE)?;
    let comp = get(wk::COMPRESSOR_STATUS)?;
    let hz = get(wk::COMPRESSOR_HZ)?;
    let bt21 = get(wk::EXTRACT_BT21)?;
    let red = get(wk::AIRFLOW_REDUCTION)?;
    let valve = get(wk::REVERSING_VALVE)?;
    let dm = get(wk::DEGREE_MINUTES)?;

    let running = |t: i64| value_at(&hz, t).map(|v| v > 5.0).unwrap_or(false);
    let in_defrost = |t: i64| {
        value_at(&defrost, t).map(|v| v == 1.0).unwrap_or(false) || value_at(&mode, t).map(is_defrost_mode).unwrap_or(false)
    };
    let on_hot_water = |t: i64| value_at(&valve, t).map(|v| v == 1.0).unwrap_or(false);

    // --- defrosts
    let dfs = intervals(&defrost, |v| v == 1.0);
    let mut defrosts = Vec::new();
    let mut prev_end: Option<i64> = None;
    for &(s, e) in &dfs {
        if s >= from && s < to {
            let ongoing = e >= cov.data_end.min(to) && in_defrost(e - MINUTE);
            let mut row = json!({
                "start": fmt_ts(s, tz),
                "end": if ongoing { Value::Null } else { json!(fmt_ts(e, tz)) },
                "duration_min": if ongoing { Value::Null } else { json!(round((e - s) as f64 / MINUTE as f64)) },
                "hot_water": on_hot_water(s) || on_hot_water(s - 2 * MINUTE),
                "reduction_start_pct": opt({
                    let st = stat(&red, s - 15 * MINUTE, s);
                    (st.covered_ms > 0).then_some(st.max)
                }),
            });
            if let Some(p) = prev_end {
                // per-minute samples while the compressor ran, between the two defrosts
                let (mut n, mut sum_bt, mut min_bt, mut sum_hz, mut frost) = (0u32, 0.0, f64::INFINITY, 0.0, 0.0);
                let mut base = f64::INFINITY;
                let mut t = p + AFTER_DEFROST;
                while t < s - 5 * MINUTE {
                    if running(t) {
                        if let Some(b) = value_at(&bt21, t) {
                            n += 1;
                            sum_bt += b;
                            min_bt = min_bt.min(b);
                            sum_hz += value_at(&hz, t).unwrap_or(0.0);
                            frost += (-b).max(0.0) / 60.0;
                        }
                        if t >= p + 15 * MINUTE && t <= p + HOUR {
                            if let Some(r) = value_at(&red, t) {
                                base = base.min(r);
                            }
                        }
                    }
                    t += MINUTE;
                }
                let hours = (s - p) as f64 / HOUR as f64;
                row["hours_since_previous"] = json!(round(hours));
                if n > 0 {
                    row["bt21_avg_c"] = json!(round(sum_bt / n as f64));
                    row["bt21_min_c"] = json!(round(min_bt));
                    row["hz_avg"] = json!(round(sum_hz / n as f64));
                    row["frost_load_kh"] = json!(round(frost));
                }
                if base.is_finite() {
                    row["reduction_base_pct"] = json!(round(base));
                    if let Some(rs) = row["reduction_start_pct"].as_f64() {
                        row["reduction_rate_pct_h"] = json!(round((rs - base) / hours));
                    }
                }
            }
            defrosts.push(row);
        }
        prev_end = Some(e);
    }

    // --- compressor stops
    let runs = intervals(&comp, |v| v == 1.0);
    let mut stops = Vec::new();
    let mut last_start: Option<i64> = None;
    for (i, &(s, e)) in runs.iter().enumerate() {
        if s < to {
            last_start = Some(s);
        }
        // a run that lasts until the end of the data has not stopped yet
        if e >= cov.data_end.min(to) || e < from || e >= to {
            continue;
        }
        let dm_at = value_at(&dm, e - MINUTE);
        let kind = if (-2..=2).any(|k| in_defrost(e + k * MINUTE)) {
            "defrost"
        } else if on_hot_water(e - MINUTE) {
            "hot water"
        } else if dm_at.map(|d| d < FORCED_STOP_DM).unwrap_or(false) {
            "forced"
        } else {
            "satisfied"
        };
        stops.push(json!({
            "stop": fmt_ts(e, tz),
            "kind": kind,
            "run_hours": round((e - s) as f64 / HOUR as f64),
            "degree_minutes": opt(dm_at),
            "off_min": runs.get(i + 1).map(|n| json!(round((n.0 - e) as f64 / MINUTE as f64))).unwrap_or(Value::Null),
        }));
    }

    Ok(json!({
        "timezone": tz.name(),
        "defrosts": defrosts,
        "stops": stops,
        "last_compressor_start": last_start.map(|t| fmt_ts(t, tz)),
        "compressor_running": runs.last().map(|r| r.1 >= cov.data_end.min(to)).unwrap_or(false),
        "notes": [
            "Defrosts: point 3126 = 1. Frost load = Σ max(0, −BT21) × time while the compressor ran (> 5 Hz), from 10 minutes after the previous defrost up to 5 minutes before this one. Reduction = airflow reduction by ice (point 1791): at the start the highest value in the 15 minutes before, the base the lowest value 15–60 minutes after the previous defrost.",
            format!("Compressor stops (point 1973 from 1 to 0): defrost when a defrost runs within 2 minutes of the stop (point 3126, or operating mode 1965 = 120/140/160), hot water when the reversing valve (2002) was on hot water, forced when the degree minutes (781) were still below {FORCED_STOP_DM}, otherwise satisfied."),
        ],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_merge_short_gaps() {
        let segs = [
            Seg { start: 0, end: 10 * MINUTE, v: 1.0 },
            Seg { start: 10 * MINUTE, end: 11 * MINUTE, v: 0.0 },
            Seg { start: 12 * MINUTE, end: 20 * MINUTE, v: 1.0 },
            Seg { start: 20 * MINUTE, end: 40 * MINUTE, v: 0.0 },
            Seg { start: 40 * MINUTE, end: 50 * MINUTE, v: 1.0 },
        ];
        assert_eq!(intervals(&segs, |v| v == 1.0), vec![(0, 20 * MINUTE), (40 * MINUTE, 50 * MINUTE)]);
    }
}
