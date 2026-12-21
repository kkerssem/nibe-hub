use anyhow::Result;
use chrono_tz::Tz;
use nibe_core::analysis;
use nibe_core::api::{AID_MODE_ON, SMART_MODE_AWAY};
use nibe_core::db::{CatalogFilter, PointInfo, Reader};
use nibe_core::loxone::{split_error, METER_ENERGY, META_LOXONE_ERROR, META_LOXONE_OK};
use nibe_core::series::{round, Agg};
use nibe_core::timeutil::{fmt_ts, now_ms, parse_bucket, parse_time};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone)]
pub struct NibeServer {
    db_path: Arc<PathBuf>,
    tz: Tz,
}

impl NibeServer {
    pub fn new(db_path: PathBuf, tz: Tz) -> Self {
        Self { db_path: Arc::new(db_path), tz }
    }

    /// Runs a (blocking) database query and turns errors into a readable tool error.
    async fn run<F>(&self, f: F) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(&Reader, Tz, i64) -> Result<Value> + Send + 'static,
    {
        let path = self.db_path.clone();
        let tz = self.tz;
        let res = tokio::task::spawn_blocking(move || {
            let reader = Reader::open(&path)?;
            f(&reader, tz, now_ms())
        })
        .await
        .map_err(|e| McpError::internal_error(format!("task aborted: {e}"), None))?;
        Ok(match res {
            Ok(v) => CallToolResult::success(vec![ContentBlock::text(serde_json::to_string(&v).unwrap_or_default())]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        })
    }
}

/// The `status` tool's answer; also served at `/api/status`.
pub fn status_json(r: &Reader, tz: Tz, now: i64) -> Result<Value> {
    let s = r.stats()?;
    let h = s.health();
    let age = h.last_ok_poll_age_secs(now);
    let healthy = h.is_healthy(now);
    // the pump's smart and aid modes, stored as extra points -1 and -2
    let mode = |id: i64, off: &str, on: &str| -> Result<Value> {
        Ok(match r.latest(id)? {
            Some((t, raw)) => json!({
                "value": match raw { Some(0) => Value::from(off), Some(1) => Value::from(on), _ => Value::Null },
                "since": fmt_ts(t, tz),
            }),
            None => Value::Null,
        })
    };
    Ok(json!({
        "healthy": healthy,
        "timezone": tz.name(),
        "now": fmt_ts(now, tz),
        "last_ok_poll": s.last_ok_poll_ms.map(|t| fmt_ts(t, tz)),
        "last_ok_poll_age_secs": age,
        "last_poll_ok": s.last_poll_ok,
        "last_poll_error": s.last_poll_error,
        "poll_interval_secs": s.poll_interval_secs,
        "points": s.points,
        "samples": s.samples,
        "history_from": s.first_sample_ms.map(|t| fmt_ts(t, tz)),
        "db_megabytes": (s.db_bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0,
        "smart_mode": mode(SMART_MODE_AWAY, "normal", "away")?,
        "aid_mode": mode(AID_MODE_ON, "off", "on")?,
        "meter": meter_json(r, tz)?,
    }))
}

/// State of the independent kWh meter (Loxone), or null when the collector reads none.
fn meter_json(r: &Reader, tz: Tz) -> Result<Value> {
    if r.point(METER_ENERGY)?.is_none() {
        return Ok(Value::Null);
    }
    let last_ok = r.meta(META_LOXONE_OK)?.and_then(|v| v.parse::<i64>().ok());
    let err = r.meta(META_LOXONE_ERROR)?.unwrap_or_default();
    let last_error = split_error(&err).map(|(t, e)| json!({"at": fmt_ts(t, tz), "error": e}));
    Ok(json!({
        "source": "Loxone Miniserver, points -3 (kW) and -4 (kWh)",
        "last_ok_read": last_ok.map(|t| fmt_ts(t, tz)),
        "last_error": last_error,
    }))
}

/// Latest values of the given points; the `current` tool's answer, also served at `/api/current`.
pub fn current_json(r: &Reader, tz: Tz, infos: &[PointInfo]) -> Result<Value> {
    let last_ok_poll = r.last_ok_poll_ms()?;
    let values: Vec<Value> = infos
        .iter()
        .map(|p| {
            let l = r.latest(p.id).ok().flatten();
            json!({
                "id": p.id, "title": p.title, "unit": p.unit,
                "value": l.and_then(|(_, raw)| raw).map(|raw| round(p.scale(raw))),
                "since": l.map(|(t, _)| fmt_ts(t, tz)),
            })
        })
        .collect();
    Ok(json!({"data_as_of": last_ok_poll.map(|t| fmt_ts(t, tz)), "values": values}))
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListArgs {
    /// Title words (all must match), e.g. "compressor power" or "BT20". A number also matches the point id.
    pub search: Option<String>,
    /// Only points with this unit, e.g. "°C", "W", "kWh", "Hz", "m³/h".
    pub unit: Option<String>,
    /// Only points that first appeared at or after this time, e.g. "-2d" or "2026-12-05" (same notation as `series`). Finds points added by a firmware update.
    pub new_since: Option<String>,
    /// Only points the pump no longer reports (missing from the newest catalogue refresh), e.g. removed by a firmware update.
    pub gone: Option<bool>,
    /// Maximum number of results (default 50, at most 500).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CurrentArgs {
    /// Point ids, e.g. [4, 22, 1801]. Leave empty to search with `search`.
    pub ids: Option<Vec<i64>>,
    /// Title words as an alternative to `ids`; returns at most 40 points.
    pub search: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DescribeArgs {
    /// Point id.
    pub id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SeriesArgs {
    /// 1 to 12 point ids.
    pub ids: Vec<i64>,
    /// Start: "-24h", "-7d", "today", "yesterday", "2026-11-01", "2026-11-01 08:00" (local time) or RFC 3339.
    pub from: String,
    /// End (default "now").
    pub to: Option<String>,
    /// "raw" (every change), "1m", "5m", "15m", "30m", "1h", "3h", "6h", "12h", "1d", "1w" or "1mo". Default "1h".
    pub bucket: Option<String>,
    /// One or more of "avg", "min", "max", "first", "last", "delta" (for counters) and "integral_kwh" (for W/kW points). Default ["avg"].
    pub aggs: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CopArgs {
    /// Start, same notation as for `series`.
    pub from: String,
    /// End (default "now").
    pub to: Option<String>,
    /// "1h", "1d", "1w" or "1mo". Default "1d".
    pub bucket: Option<String>,
}

#[tool_router]
impl NibeServer {
    #[tool(description = "Health of the collector and the database: last successful poll, number of points and samples, database size, history range and the age of the newest data. Also the pump's smart_mode (normal/away) and aid_mode (off/on, emergency operation without compressor) with the time they last changed, and the state of the independent kWh meter (meter: last successful read and last error; null when none is configured). Call this first when data looks stale.")]
    async fn status(&self) -> Result<CallToolResult, McpError> {
        self.run(status_json).await
    }

    #[tool(description = "Search the catalogue of NIBE data points by title words, unit or id. Returns id, title, unit, scale divisor, whether the point is writable on the heat pump (this server never writes), the Modbus register and first_seen (when the collector first found the point). Use `new_since` to find points a firmware update added and `gone` for points the pump no longer reports (they keep their history and show last_seen). The catalogue is refreshed when the collector starts and daily, so a firmware change shows up within a day.")]
    async fn list_points(&self, Parameters(a): Parameters<ListArgs>) -> Result<CallToolResult, McpError> {
        self.run(move |r, tz, now| {
            let filter = CatalogFilter {
                first_seen_from_ms: a.new_since.as_deref().map(|s| parse_time(s, now, tz)).transpose()?,
                gone_only: a.gone.unwrap_or(false),
            };
            let pts = r.search_filtered(a.search.as_deref(), a.unit.as_deref(), &filter, a.limit.unwrap_or(50))?;
            let refreshed = r.last_catalog_ms()?;
            Ok(json!({
                "count": pts.len(),
                "catalogue_refreshed": refreshed.map(|t| fmt_ts(t, tz)),
                "points": pts.iter().map(|p| {
                    let mut v = json!({
                        "id": p.id, "title": p.title, "unit": p.unit, "divisor": p.divisor,
                        "writable": p.writable, "modbus_register": p.modbus_register,
                        "first_seen": fmt_ts(p.first_seen_ms, tz),
                    });
                    if Some(p.last_seen_ms) != refreshed {
                        v["last_seen"] = json!(fmt_ts(p.last_seen_ms, tz));
                    }
                    v
                }).collect::<Vec<_>>(),
            }))
        })
        .await
    }

    #[tool(description = "Full catalogue entry for one point, including NIBE's description of the value coding (for example '20 = Stopped, 40 = Starting, 60 = Running'), its latest value, when the collector first found the point and whether the pump still reports it.")]
    async fn describe_point(&self, Parameters(a): Parameters<DescribeArgs>) -> Result<CallToolResult, McpError> {
        self.run(move |r, tz, _| {
            let p = r.point(a.id)?.ok_or_else(|| anyhow::anyhow!("point {} does not exist", a.id))?;
            let latest = r.latest(a.id)?;
            Ok(json!({
                "point": p,
                "latest_value": latest.and_then(|(_, raw)| raw).map(|raw| round(p.scale(raw))),
                "value_last_changed": latest.map(|(t, _)| fmt_ts(t, tz)),
                "first_seen": fmt_ts(p.first_seen_ms, tz),
                "last_seen_in_catalogue": fmt_ts(p.last_seen_ms, tz),
                "still_reported": Some(p.last_seen_ms) == r.last_catalog_ms()?,
            }))
        })
        .await
    }

    #[tool(description = "Latest known values (scaled to their unit) for the given point ids, or for points matching a title search. 'since' is when the value last changed, not when it was last measured; use status for the measurement time. A null value means the sensor is not connected.")]
    async fn current(&self, Parameters(a): Parameters<CurrentArgs>) -> Result<CallToolResult, McpError> {
        self.run(move |r, tz, _| {
            let infos = match (a.ids, a.search) {
                (Some(ids), _) if !ids.is_empty() => {
                    anyhow::ensure!(ids.len() <= 60, "at most 60 points at a time");
                    let mut v = Vec::new();
                    for id in ids {
                        v.push(r.point(id)?.ok_or_else(|| anyhow::anyhow!("point {id} does not exist"))?);
                    }
                    v
                }
                (_, Some(q)) => r.search(Some(&q), None, 40)?,
                _ => anyhow::bail!("give `ids` or `search`"),
            };
            current_json(r, tz, &infos)
        })
        .await
    }

    #[tool(description = "Time series for 1-12 points, aggregated per time bucket with time-weighted averages (the store only keeps changes, so plain sample averages would be wrong). Use bucket 'raw' for every recorded change. Use aggs 'delta' for cumulative kWh counters and 'integral_kwh' for power points in W or kW. 'coverage' (0-1) shows how much of each bucket the collector actually measured; gaps are never filled in.")]
    async fn series(&self, Parameters(a): Parameters<SeriesArgs>) -> Result<CallToolResult, McpError> {
        self.run(move |r, tz, now| {
            let from = parse_time(&a.from, now, tz)?;
            let to = parse_time(a.to.as_deref().unwrap_or("now"), now, tz)?;
            let bucket = parse_bucket(a.bucket.as_deref().unwrap_or("1h"))?;
            let aggs = a.aggs.unwrap_or_default().iter().map(|s| Agg::parse(s)).collect::<Result<Vec<_>>>()?;
            analysis::series_table(r, tz, &a.ids, from, to, bucket, &aggs)
        })
        .await
    }

    #[tool(description = "Efficiency overview per bucket (3h, day, week, month) for the NIBE S735C: electricity from integrated power (elec_unit_kwh, elec_compressor_kwh), heat from the pump's energy-log counters (heat_kwh incl. additional heat, heat_compressor_only_kwh, split into heating_kwh and hotwater_kwh), and cop_unit = heat_kwh / elec_unit_kwh and cop_compressor = heat_compressor_only_kwh / elec_compressor_kwh. Where the independent kWh meter covers the bucket, elec_measured_kwh and cop_measured = heat_kwh / elec_measured_kwh are given too. elec_kwh and cop are the best figure per bucket (elec_source: the meter, else the pump's total consumption counter 28393, which agrees with the meter within about 1%): prefer cop, the unit's own power reading (22130) reads about 10% low. A COP is only given with at least 1 kWh of heat in the bucket, so short buckets at low load stay empty: use 3h or longer. Also average outdoor and exhaust-air temperature and the compressor duty fraction; lifetime_*_delta_kwh are informational only and are not COP inputs. The heat is NIBE's own estimate, not an independent heat meter. Read the 'notes' in the result before drawing conclusions.")]
    async fn cop(&self, Parameters(a): Parameters<CopArgs>) -> Result<CallToolResult, McpError> {
        self.run(move |r, tz, now| {
            let from = parse_time(&a.from, now, tz)?;
            let to = parse_time(a.to.as_deref().unwrap_or("now"), now, tz)?;
            let bucket = parse_bucket(a.bucket.as_deref().unwrap_or("1d"))?;
            analysis::cop_table(r, tz, from, to, bucket)
        })
        .await
    }
}

#[tool_handler(
    name = "nibe-history",
    version = "0.1.0",
    instructions = "Read-only history of a NIBE S735C-7 exhaust-air heat pump, collected every minute from its local REST API. Workflow: call `status` to check data freshness, `list_points`/`describe_point` to find point ids, `current` for latest values, `series` for history (time-weighted aggregation per bucket) and `cop` for efficiency per hour/day. Values are already scaled to their unit (the catalogue's divisor has been applied). The store only keeps value changes, so a flat line is a value that did not change, and gaps appear as a coverage below 1 rather than as invented data. Useful points: 4 outdoor temperature BT1, 22 exhaust air BT20 (the heat source), 23 air after the evaporator BT21, 1801 compressor power in W, 22130 total unit power in kW, 1799 compressor frequency in Hz, 5205 real air flow in m3/h, 5952 fan speed in percent, 781 degree minutes, 1973 compressor status (1 = on). Two extra points with negative ids are not NIBE data points but the pump's device modes, usable in `current` and `series` like any point: -1 smart mode away (1 = away, 0 = normal) and -2 aid mode (1 = on: emergency operation, compressor off). Check them when temperatures or power use look unusual. When a kWh meter is configured, -3 is the measured power of the whole unit in kW and -4 the meter reading in kWh (use aggs delta), read from a Loxone Miniserver; they are independent of the pump and more accurate than 22130."
)]
impl ServerHandler for NibeServer {}
