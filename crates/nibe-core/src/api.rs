//! Types for the local NIBE REST API (`/api/v1/devices/{n}/points`).

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize)]
pub struct ApiPoint {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub metadata: ApiMeta,
    pub value: ApiValue,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiMeta {
    #[serde(rename = "variableId")]
    pub variable_id: i64,
    #[serde(rename = "variableType", default)]
    pub variable_type: String,
    #[serde(rename = "variableSize", default)]
    pub variable_size: String,
    #[serde(default)]
    pub unit: String,
    #[serde(rename = "modbusRegisterType", default)]
    pub modbus_register_type: String,
    #[serde(rename = "modbusRegisterID", default)]
    pub modbus_register_id: Option<i64>,
    #[serde(rename = "isWritable", default)]
    pub is_writable: bool,
    #[serde(default = "one")]
    pub divisor: i64,
}

fn one() -> i64 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiValue {
    #[serde(rename = "variableId", default)]
    pub variable_id: i64,
    #[serde(rename = "isOk", default = "yes")]
    pub is_ok: bool,
    #[serde(rename = "integerValue", default)]
    pub integer_value: i64,
}

fn yes() -> bool {
    true
}

impl ApiPoint {
    /// The raw value, or `None` if the sensor is missing or the value is not valid.
    pub fn raw(&self) -> Option<i64> {
        normalize_raw(&self.metadata.variable_size, self.value.is_ok, self.value.integer_value)
    }
}

/// NIBE returns -32768 (s16) for a sensor that is not connected.
/// (255 in a u8 is an ordinary value, e.g. "not configured", and is kept.)
pub fn normalize_raw(size: &str, is_ok: bool, v: i64) -> Option<i64> {
    if !is_ok {
        return None;
    }
    if size == "s16" && v == -32768 {
        return None;
    }
    Some(v)
}

/// Parses the response of `GET /points` (map id -> point).
pub fn parse_points(body: &[u8]) -> Result<BTreeMap<i64, ApiPoint>> {
    let map: BTreeMap<String, ApiPoint> = serde_json::from_slice(body)?;
    let mut out = BTreeMap::new();
    for (k, p) in map {
        let id: i64 = k.parse().map_err(|_| anyhow!("invalid point id {k:?}"))?;
        out.insert(id, p);
    }
    Ok(out)
}

/// Parses the response of `GET /points/{id}`. Accepts a single point, a list or a map,
/// so an unexpected shape of the firmware response is not immediately fatal.
pub fn parse_point_response(body: &[u8]) -> Result<Vec<ApiPoint>> {
    let v: Value = serde_json::from_slice(body)?;
    let mut out = Vec::new();
    match v {
        Value::Array(items) => {
            for it in items {
                out.push(serde_json::from_value(it)?);
            }
        }
        Value::Object(ref m) if m.contains_key("metadata") && m.contains_key("value") => {
            out.push(serde_json::from_value(v)?);
        }
        Value::Object(m) => {
            for (_, it) in m {
                out.push(serde_json::from_value(it)?);
            }
        }
        _ => return Err(anyhow!("unexpected response to point request")),
    }
    // An empty answer is not a successful read: without this, `{}` or `[]` would store
    // nothing and still count as a good poll.
    if out.is_empty() {
        return Err(anyhow!("empty response to point request"));
    }
    Ok(out)
}

/// The modes from `GET /api/v1/devices/{n}`. They are not data points, so the collector
/// stores them as the extra points [`SMART_MODE_AWAY`] and [`AID_MODE_ON`].
#[derive(Debug, Clone, Deserialize)]
pub struct ApiDevice {
    #[serde(rename = "smartMode", default)]
    pub smart_mode: Option<String>,
    #[serde(rename = "aidMode", default)]
    pub aid_mode: Option<String>,
}

/// Extra point: 1 while the pump's smart mode is "away", 0 for "normal".
pub const SMART_MODE_AWAY: i64 = -1;
/// Extra point: 1 while aid mode (emergency operation) is on, 0 when off.
pub const AID_MODE_ON: i64 = -2;

/// Parses the response of `GET /api/v1/devices/{n}`.
pub fn parse_device(body: &[u8]) -> Result<ApiDevice> {
    Ok(serde_json::from_slice(body)?)
}

impl ApiDevice {
    /// The two modes as values for [`SMART_MODE_AWAY`] and [`AID_MODE_ON`], plus a note for
    /// every mode that is missing or has a value not known here. Such a mode is stored as
    /// `None`, so it never keeps showing an outdated "normal" or "off".
    pub fn values(&self) -> (Vec<(i64, Option<i64>)>, Vec<String>) {
        let mut values = Vec::new();
        let mut unknown = Vec::new();
        for (id, name, v, off, on) in [
            (SMART_MODE_AWAY, "smartMode", &self.smart_mode, "normal", "away"),
            (AID_MODE_ON, "aidMode", &self.aid_mode, "off", "on"),
        ] {
            let raw = match v.as_deref() {
                Some(s) if s == off => Some(0),
                Some(s) if s == on => Some(1),
                Some(s) => {
                    unknown.push(format!("{name}={s:?}"));
                    None
                }
                None => {
                    unknown.push(format!("{name} missing"));
                    None
                }
            };
            values.push((id, raw));
        }
        (values, unknown)
    }
}

/// Catalogue entries for the extra points, so they can be listed, described and queried
/// like the pump's own points.
pub fn device_points() -> BTreeMap<i64, ApiPoint> {
    let point = |id: i64, title: &str, description: &str| ApiPoint {
        title: title.to_string(),
        description: description.to_string(),
        metadata: ApiMeta {
            variable_id: id,
            variable_type: "integer".into(),
            variable_size: "u8".into(),
            unit: String::new(),
            modbus_register_type: String::new(),
            modbus_register_id: None,
            is_writable: false,
            divisor: 1,
        },
        value: ApiValue { variable_id: id, is_ok: true, integer_value: 0 },
    };
    BTreeMap::from([
        (
            SMART_MODE_AWAY,
            point(
                SMART_MODE_AWAY,
                "Smart mode away (device info)",
                "Not a NIBE data point: smartMode from GET /api/v1/devices/{n}. 0 = normal, 1 = away (heating and hot water at their away settings).",
            ),
        ),
        (
            AID_MODE_ON,
            point(
                AID_MODE_ON,
                "Aid mode (device info)",
                "Not a NIBE data point: aidMode from GET /api/v1/devices/{n}. 0 = off, 1 = on (emergency operation: compressor off, heat from the additional heater only).",
            ),
        ),
    ])
}

/// Removes the soft hyphens (U+00AD) that the API includes in titles.
pub fn clean_title(s: &str) -> String {
    s.chars().filter(|c| *c != '\u{00ad}').collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim response of `GET /api/v1/devices/0/points/1801` from an S735C-7 (firmware 4.6.x).
    const POINT_1801: &str = r#"{"title": "Compres­sor power input", "description": "", "metadata": {"type": "metadata", "variableId": 1801, "variableType": "integer", "variableSize": "u16", "unit": "W", "modbusRegisterType": "MODBUS_INPUT_REGISTER", "shortUnit": "W", "isWritable": false, "divisor": 1, "decimal": 0, "modbusRegisterID": 1048, "minValue": 0, "maxValue": 0, "intDefaultValue": 0, "change": 202, "stringDefaultValue": ""}, "value": {"type": "datavalue", "isOk": true, "variableId": 1801, "integerValue": 372, "stringValue": ""}}"#;

    #[test]
    fn single_point_response_from_the_pump() {
        let pts = parse_point_response(POINT_1801.as_bytes()).unwrap();
        assert_eq!(pts.len(), 1);
        let p = &pts[0];
        assert_eq!((p.metadata.variable_id, p.raw()), (1801, Some(372)));
        assert_eq!(clean_title(&p.title), "Compressor power input");
    }

    /// Verbatim response of `GET /api/v1/devices/0` from an S735C-7 (firmware 4.14.6).
    const DEVICE_0: &str = r#"{"product":{"serialNumber":"00000000000000","name":"","manufacturer":"NIBE","firmwareId":"nibe-n"},"deviceIndex":0,"aidMode":"off","smartMode":"normal"}"#;

    #[test]
    fn device_modes_become_extra_points() {
        let d = parse_device(DEVICE_0.as_bytes()).unwrap();
        assert_eq!(d.values(), (vec![(SMART_MODE_AWAY, Some(0)), (AID_MODE_ON, Some(0))], vec![]));
        let d = parse_device(br#"{"aidMode":"on","smartMode":"away"}"#).unwrap();
        assert_eq!(d.values().0, vec![(SMART_MODE_AWAY, Some(1)), (AID_MODE_ON, Some(1))]);
        // an unknown or missing mode is stored without a value, the other one is kept
        let d = parse_device(br#"{"smartMode":"vacation"}"#).unwrap();
        assert_eq!(
            d.values(),
            (vec![(SMART_MODE_AWAY, None), (AID_MODE_ON, None)], vec!["smartMode=\"vacation\"".to_string(), "aidMode missing".to_string()])
        );
        let d = parse_device(br#"{"aidMode":"on","smartMode":"party"}"#).unwrap();
        assert_eq!(d.values().0, vec![(SMART_MODE_AWAY, None), (AID_MODE_ON, Some(1))]);
        // the catalogue entries can never collide with the pump's own (positive) ids
        assert!(device_points().keys().all(|id| *id < 0));
    }

    #[test]
    fn not_found_and_empty_responses_are_errors() {
        // the pump answers 404 with this body; `get` fails on the status first, but the parser must not accept it either
        assert!(parse_point_response(br#"{"error": "Point not found"}"#).is_err());
        // a 200 with no points must not count as a successful read
        assert!(parse_point_response(b"{}").is_err());
        assert!(parse_point_response(b"[]").is_err());
    }
}
