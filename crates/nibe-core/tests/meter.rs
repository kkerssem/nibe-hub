//! The independent kWh meter (point -4), and the pump's consumption counter (28393) as the
//! fallback, in the COP and energy tables.

use nibe_core::analysis::cop_table;
use nibe_core::api::ApiPoint;
use nibe_core::dashboard::energy_table;
use nibe_core::db::{Reader, Store};
use nibe_core::loxone::{meter_points, METER_ENERGY, METER_POWER};
use nibe_core::timeutil::{parse_tz, Bucket};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const HOUR: i64 = 3_600_000;

fn point(id: i64, title: &str, unit: &str, divisor: i64) -> ApiPoint {
    serde_json::from_value(json!({
        "title": title, "description": "",
        "metadata": {"variableId": id, "variableType": "integer", "variableSize": "u32", "unit": unit,
                     "modbusRegisterType": "MODBUS_INPUT_REGISTER", "modbusRegisterID": 1, "isWritable": false, "divisor": divisor},
        "value": {"variableId": id, "isOk": true, "integerValue": 0}
    }))
    .unwrap()
}

/// Four hours of polls every minute. Heat: 1.8 + 0.2 kWh per hour from the energy-log counters
/// and the hourly log. The unit's own power reads 500 W, the meter counts 550 Wh per hour, and
/// the meter could not be read in minutes 150-170, a third of the third hour, and in minutes
/// 200-202, a few minutes of the fourth. The pump's total consumption counter counts 560 Wh per
/// hour in steps of 0.1 kWh, without gaps.
fn record(name: &str, with_meter: bool) -> Reader {
    let path = std::env::temp_dir().join(format!("nibe-test-{}-{name}.db", std::process::id()));
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    let mut st = Store::open(&path).unwrap();
    st.set_meta("poll_interval_secs", "60").unwrap();
    let mut cat = BTreeMap::new();
    for (id, title, unit, div) in [
        (22130, "Instantaneous used power", "W", 1),
        (1801, "Compressor power input", "W", 1),
        (27378, "Heating, compressor only", "kWh", 10),
        (27379, "Hot water, compressor only", "kWh", 10),
        (27382, "Heating, including int. add. heat", "kWh", 10),
        (27383, "Hot water, including int. add. heat", "kWh", 10),
        (4, "Current outdoor temperature (BT1)", "°C", 10),
        (22, "Exhaust air (BT20)", "°C", 10),
        (1973, "Compressor status", "", 1),
        (25154, "Energy log produced heating", "kWh", 10),
        (25155, "Energy log produced hot water", "kWh", 10),
        (25158, "Energy log used heating", "kWh", 10),
        (25159, "Energy log used hot water", "kWh", 10),
        (25162, "Energy log used add. heat heating", "kWh", 10),
        (25163, "Energy log used add. heat hot water", "kWh", 10),
        (28393, "Tot. consumption", "kWh", 10),
    ] {
        cat.insert(id, point(id, title, unit, div));
    }
    if with_meter {
        cat.extend(meter_points());
    }
    st.upsert_catalog(&cat, 0).unwrap();
    for m in 0..=240 {
        let mut values = vec![
            (22130, Some(500)),
            (1801, Some(400)),
            (27382, Some(10_000 + m * 18 / 60)),
            (27383, Some(5_000 + m * 2 / 60)),
            (27378, Some(9_000 + m * 16 / 60)),
            (27379, Some(4_500 + m * 2 / 60)),
            (4, Some(55)),
            (22, Some(210)),
            (1973, Some(1)),
            // the hourly log: the hour that just ended
            (25154, Some(18)),
            (25155, Some(2)),
            (25158, Some(4)),
            (25159, Some(1)),
            (25162, Some(0)),
            (25163, Some(0)),
            (28393, Some(40_000 + m * 56 / 600)),
        ];
        if with_meter {
            let gap = (150..=170).contains(&m) || (200..=202).contains(&m);
            values.push((METER_POWER, (!gap).then_some(550)));
            values.push((METER_ENERGY, (!gap).then_some(1_000 + m * 550 / 60)));
        }
        st.record(m * 60_000, &values).unwrap();
        st.log_poll(m * 60_000, "full", true, values.len(), 0, 5, None);
    }
    Reader::open(&path).unwrap()
}

fn col(v: &Value, name: &str) -> usize {
    v["columns"].as_array().unwrap().iter().position(|c| c == name).unwrap_or_else(|| panic!("no column {name}"))
}

fn approx(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 0.01)
}

#[test]
fn cop_uses_the_meter_where_it_covers_the_bucket() {
    let r = record("meter-cop", true);
    let tz = parse_tz("Europe/Amsterdam").unwrap();
    let v = cop_table(&r, tz, 0, 4 * HOUR + HOUR / 2, Bucket::Fixed(HOUR)).unwrap();
    let rows = v["rows"].as_array().unwrap();
    let (em, cm, cu) = (col(&v, "elec_measured_kwh"), col(&v, "cop_measured"), col(&v, "cop_unit"));
    let (e, src, c) = (col(&v, "elec_kwh"), col(&v, "elec_source"), col(&v, "cop"));
    for row in &rows[..2] {
        assert!(approx(row[em].as_f64(), 0.55), "{row}");
        // the best figure is the meter's
        assert_eq!(row[src], json!("meter"), "{row}");
        assert!(approx(row[e].as_f64(), 0.55) && approx(row[c].as_f64(), 2.0 / 0.55), "{row}");
        assert!(approx(row[cm].as_f64(), 2.0 / 0.55), "{row}");
        // the unit's own reading stays next to it
        assert!(approx(row[cu].as_f64(), 4.0), "{row}");
    }
    // a third of the third hour unmeasured: no measured value rather than a guess
    assert!(rows[2][em].is_null() && rows[2][cm].is_null(), "{}", rows[2]);
    // and the counter's 0.5 kWh in one hour is too coarse to stand in for it
    assert!(rows[2][e].is_null() && rows[2][src].is_null() && rows[2][c].is_null(), "{}", rows[2]);
    // a few minutes missing: still measured, and the counter loses nothing over the gap
    assert!(approx(rows[3][em].as_f64(), 0.55), "{}", rows[3]);
}

#[test]
fn cop_without_a_meter_says_so() {
    let r = record("meter-none", false);
    let tz = parse_tz("Europe/Amsterdam").unwrap();
    let v = cop_table(&r, tz, 0, 2 * HOUR, Bucket::Fixed(HOUR)).unwrap();
    assert!(v["rows"][0][col(&v, "elec_measured_kwh")].is_null());
    assert!(v["notes"].to_string().contains("no kWh meter is configured"));
    // over four hours the counter has counted enough: 2.2 kWh, rounded down to its 0.1 steps
    let v = cop_table(&r, tz, 0, 4 * HOUR, Bucket::Day).unwrap();
    let row = &v["rows"][0];
    assert_eq!(row[col(&v, "elec_source")], json!("counter"), "{row}");
    assert!(approx(row[col(&v, "elec_kwh")].as_f64(), 2.2), "{row}");
    assert!(approx(row[col(&v, "cop")].as_f64(), row[col(&v, "heat_kwh")].as_f64().unwrap() / 2.2), "{row}");
    let v = energy_table(&r, tz, 0, 2 * HOUR, Bucket::Fixed(HOUR)).unwrap();
    assert!(v["rows"][0][col(&v, "measured_kwh")].is_null());
    assert_eq!(v["rows"][0][col(&v, "measured_hours")], json!(0));
    assert_eq!(v["rows"][0][col(&v, "counter_hours")], json!(1));
}

#[test]
fn energy_table_counts_measured_hours() {
    let r = record("meter-energy", true);
    let tz = parse_tz("Europe/Amsterdam").unwrap();
    let v = energy_table(&r, tz, 0, 3 * HOUR, Bucket::Fixed(HOUR)).unwrap();
    let rows = v["rows"].as_array().unwrap();
    let (mk, mh, h) = (col(&v, "measured_kwh"), col(&v, "measured_hours"), col(&v, "hours"));
    assert_eq!(rows.len(), 3);
    for row in &rows[..2] {
        assert_eq!(row[h], json!(1), "{row}");
        assert_eq!(row[mh], json!(1), "{row}");
        assert!(approx(row[mk].as_f64(), 0.55), "{row}");
    }
    // the hour with the gap has a log value but no measurement
    assert_eq!(rows[2][h], json!(1));
    assert_eq!(rows[2][mh], json!(0));
    assert!(rows[2][mk].is_null());
    // ... so the counter fills it in
    let (ck, chs) = (col(&v, "counter_kwh"), col(&v, "counter_hours"));
    assert_eq!(rows[2][chs], json!(1));
    assert!(rows[2][ck].as_f64().is_some_and(|x| (0.5..=0.6).contains(&x)), "{}", rows[2]);
    assert_eq!(rows[0][chs], json!(0));
    assert!(rows[0][ck].is_null());
    // one bucket over all three (a local day): two of the three hours measured
    let v = energy_table(&r, tz, 0, 3 * HOUR, Bucket::Day).unwrap();
    let row = &v["rows"][0];
    assert_eq!((row[col(&v, "hours")].clone(), row[col(&v, "measured_hours")].clone()), (json!(3), json!(2)));
    assert!(approx(row[col(&v, "measured_kwh")].as_f64(), 1.1), "{row}");
    assert_eq!(row[col(&v, "counter_hours")], json!(1));
}
