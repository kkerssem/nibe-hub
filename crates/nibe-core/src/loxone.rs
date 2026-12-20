//! The heat pump's own kWh meter, read from a Loxone Miniserver.
//!
//! The Miniserver's HTTP API answers `GET /jdev/sps/io/{uuid}/all` for a Meter block with all
//! of its outputs. Only two are used: `Pf` (power in kW) and `Mrc` (meter reading for
//! consumption in kWh). They are stored as the extra points [`METER_POWER`] and
//! [`METER_ENERGY`], with negative ids so they can never collide with the pump's.

use crate::api::{ApiMeta, ApiPoint, ApiValue};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;

/// Extra point: power measured by the Loxone meter, stored in W (divisor 1000, shown in kW).
pub const METER_POWER: i64 = -3;
/// Extra point: meter reading of the Loxone meter, stored in Wh (divisor 1000, shown in kWh).
pub const METER_ENERGY: i64 = -4;

/// `meta` key: when the collector last read the meter successfully (ms since the epoch).
pub const META_LOXONE_OK: &str = "loxone_last_ok_ms";
/// `meta` key: the last failed read as `"<ms> <error>"`, or empty after a successful read.
pub const META_LOXONE_ERROR: &str = "loxone_last_error";

/// Splits a [`META_LOXONE_ERROR`] value into its time and text.
pub fn split_error(v: &str) -> Option<(i64, &str)> {
    let (t, e) = v.split_once(' ')?;
    Some((t.parse().ok()?, e))
}

/// The values of one meter read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeterReading {
    pub power_kw: f64,
    pub energy_kwh: f64,
}

impl MeterReading {
    /// Raw values for [`METER_POWER`] (W) and [`METER_ENERGY`] (Wh).
    pub fn values(&self) -> Vec<(i64, Option<i64>)> {
        vec![
            (METER_POWER, Some((self.power_kw * 1000.0).round() as i64)),
            (METER_ENERGY, Some((self.energy_kwh * 1000.0).round() as i64)),
        ]
    }

    /// The values to store when the meter could not be read: no value rather than the last
    /// one, so a failed read shows as a gap instead of a flat line.
    pub fn missing() -> Vec<(i64, Option<i64>)> {
        vec![(METER_POWER, None), (METER_ENERGY, None)]
    }
}

/// Parses the response of `GET /jdev/sps/io/{uuid}/all` for a Meter block.
///
/// The outputs are looked up by name, not by number, so a firmware that reorders them still
/// works. Any code other than 200 is an error (403 = the user has no right to the block,
/// for example because it only has internal access and the request came from another subnet).
pub fn parse_meter_all(body: &[u8]) -> Result<MeterReading> {
    let v: Value = serde_json::from_slice(body).map_err(|e| anyhow!("Loxone response is not JSON: {e}"))?;
    let ll = v.get("LL").and_then(Value::as_object).ok_or_else(|| anyhow!("Loxone response has no \"LL\" object"))?;
    let code = match ll.get("Code").or_else(|| ll.get("code")) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => bail!("Loxone response has no code"),
    };
    if code != "200" {
        let hint = match code.as_str() {
            "401" => " (wrong user or password, or the user lacks the Web/Apps right)",
            "403" => " (the user has no right to this block; internal-only rights do not cover requests from another subnet)",
            "404" => " (no block with this uuid; check LOXONE_METER_UUID)",
            _ => "",
        };
        bail!("Loxone answered code {code}{hint}");
    }
    let output = |name: &str| -> Result<f64> {
        ll.values()
            .filter_map(Value::as_object)
            .find(|o| o.get("name").and_then(Value::as_str) == Some(name))
            .and_then(|o| o.get("value"))
            .and_then(|v| match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse().ok(),
                _ => None,
            })
            .filter(|x| x.is_finite())
            .ok_or_else(|| anyhow!("Loxone response has no numeric output {name:?}; is LOXONE_METER_UUID a Meter block?"))
    };
    Ok(MeterReading { power_kw: output("Pf")?, energy_kwh: output("Mrc")? })
}

/// The Miniserver's serial number in the form Loxone uses in its certificate names:
/// 12 hex digits, lower case, without separators. Accepts `504F94A1274B` and
/// `50:4F:94:A1:27:4B`.
pub fn normalize_serial(s: &str) -> Result<String> {
    let hex: String = s.chars().filter(|c| !matches!(c, ':' | '-' | ' ')).collect::<String>().to_ascii_lowercase();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("{s:?} is not a Miniserver serial number (12 hex digits, e.g. 504F94A1274B)");
    }
    Ok(hex)
}

/// The host name under which the Miniserver's Let's Encrypt certificate is valid for a given
/// IP address: `192-168-20-12.<serial>.dyndns.loxonecloud.com`. The collector connects to the
/// IP directly, so the name is only used for TLS (SNI and the certificate check), not looked up.
pub fn certificate_host(ip: Ipv4Addr, serial: &str) -> String {
    let [a, b, c, d] = ip.octets();
    format!("{a}-{b}-{c}-{d}.{serial}.dyndns.loxonecloud.com")
}

/// Catalogue entries for the meter points, so they can be listed, described and queried like
/// the pump's own points.
pub fn meter_points() -> BTreeMap<i64, ApiPoint> {
    let point = |id: i64, title: &str, description: &str, unit: &str| ApiPoint {
        title: title.to_string(),
        description: description.to_string(),
        metadata: ApiMeta {
            variable_id: id,
            variable_type: "integer".into(),
            variable_size: "s32".into(),
            unit: unit.into(),
            modbus_register_type: String::new(),
            modbus_register_id: None,
            is_writable: false,
            divisor: 1000,
        },
        value: ApiValue { variable_id: id, is_ok: true, integer_value: 0 },
    };
    BTreeMap::from([
        (
            METER_POWER,
            point(
                METER_POWER,
                "Measured power (Loxone meter)",
                "Not a NIBE data point: output Pf of the Loxone Meter block on the heat pump's own breaker group, read from the Miniserver. Power of the whole unit in kW, measured independently of the pump.",
                "kW",
            ),
        ),
        (
            METER_ENERGY,
            point(
                METER_ENERGY,
                "Measured energy (Loxone meter)",
                "Not a NIBE data point: output Mrc (meter reading) of the Loxone Meter block on the heat pump's own breaker group, read from the Miniserver. Cumulative kWh; use the delta aggregation.",
                "kWh",
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim response of a Miniserver Gen 2 (firmware 17.3.12.11) to
    /// `GET /jdev/sps/io/{uuid}/all` for a Meter block.
    const METER_ALL: &[u8] = include_bytes!("../../../testdata/loxone_meter_all.json");

    #[test]
    fn meter_response_from_the_miniserver() {
        let r = parse_meter_all(METER_ALL).unwrap();
        assert_eq!(r, MeterReading { power_kw: 0.496, energy_kwh: 1.266 });
        assert_eq!(r.values(), vec![(METER_POWER, Some(496)), (METER_ENERGY, Some(1266))]);
    }

    #[test]
    fn error_codes_and_odd_responses() {
        let forbidden = br#"{"LL": { "control": "dev/sps/io/x/all", "value": "", "Code": "403"}}"#;
        let e = parse_meter_all(forbidden).unwrap_err().to_string();
        assert!(e.contains("403") && e.contains("subnet"), "{e}");
        assert!(parse_meter_all(b"<html><errorcode>401</errorcode></html>").is_err());
        // a block without the meter outputs, e.g. a wrong uuid pointing at a switch
        assert!(parse_meter_all(br#"{"LL": {"value": "1", "Code": "200", "output0": {"name": "Q", "nr": 1, "value": 1}}}"#).is_err());
        // values as strings are accepted
        let s = br#"{"LL": {"Code": "200", "a": {"name": "Pf", "value": "0.5"}, "b": {"name": "Mrc", "value": "12.25"}}}"#;
        assert_eq!(parse_meter_all(s).unwrap(), MeterReading { power_kw: 0.5, energy_kwh: 12.25 });
    }

    #[test]
    fn serial_and_certificate_host() {
        assert_eq!(normalize_serial("504F94A1274B").unwrap(), "504f94a1274b");
        assert_eq!(normalize_serial("50:4F:94:A1:27:4B").unwrap(), "504f94a1274b");
        assert!(normalize_serial("504F94A1274").is_err());
        assert!(normalize_serial("504F94A1274Z").is_err());
        assert_eq!(
            certificate_host(Ipv4Addr::new(192, 168, 20, 12), "504f94a1274b"),
            "192-168-20-12.504f94a1274b.dyndns.loxonecloud.com"
        );
    }

    #[test]
    fn meter_points_never_collide_with_the_pump() {
        let pts = meter_points();
        assert!(pts.keys().all(|id| *id < 0));
        assert!(!pts.contains_key(&crate::api::SMART_MODE_AWAY) && !pts.contains_key(&crate::api::AID_MODE_ON));
        assert_eq!(pts[&METER_ENERGY].metadata.divisor, 1000);
        assert_eq!(MeterReading::missing(), vec![(METER_POWER, None), (METER_ENERGY, None)]);
    }
}
