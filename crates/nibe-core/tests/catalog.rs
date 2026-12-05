use nibe_core::api::ApiPoint;
use nibe_core::db::{CatalogFilter, Reader, Store};
use serde_json::json;
use std::collections::BTreeMap;

fn point(id: i64, title: &str) -> ApiPoint {
    serde_json::from_value(json!({
        "title": title, "description": "",
        "metadata": {"variableId": id, "variableType": "integer", "variableSize": "u16", "unit": "",
                     "modbusRegisterType": "MODBUS_INPUT_REGISTER", "modbusRegisterID": 1, "isWritable": false, "divisor": 1},
        "value": {"variableId": id, "isOk": true, "integerValue": 0}
    }))
    .unwrap()
}

fn tmp_db(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("nibe-test-{}-{name}.db", std::process::id()));
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", p.display()));
    }
    p
}

fn ids(pts: &[nibe_core::db::PointInfo]) -> Vec<i64> {
    pts.iter().map(|p| p.id).collect()
}

#[test]
fn firmware_update_shows_added_and_removed_points() {
    let path = tmp_db("catalog");
    let mut st = Store::open(&path).unwrap();
    // old firmware: points 1 and 2
    st.upsert_catalog(&BTreeMap::from([(1, point(1, "Kept")), (2, point(2, "Removed"))]), 1_000).unwrap();
    // daily refresh after the update: 2 is gone, 3 is new, 1 got a new title
    st.upsert_catalog(&BTreeMap::from([(1, point(1, "Kept, renamed")), (3, point(3, "Added"))]), 5_000).unwrap();

    let r = Reader::open(&path).unwrap();
    assert_eq!(r.last_catalog_ms().unwrap(), Some(5_000));
    let all = r.search(None, None, 50).unwrap();
    assert_eq!(ids(&all), vec![1, 2, 3]);
    let p1 = &all[0];
    assert_eq!((p1.title.as_str(), p1.first_seen_ms, p1.last_seen_ms), ("Kept, renamed", 1_000, 5_000));

    let new = r.search_filtered(None, None, &CatalogFilter { first_seen_from_ms: Some(2_000), gone_only: false }, 50).unwrap();
    assert_eq!(ids(&new), vec![3]);
    let gone = r.search_filtered(None, None, &CatalogFilter { first_seen_from_ms: None, gone_only: true }, 50).unwrap();
    assert_eq!(ids(&gone), vec![2]);
    assert_eq!(gone[0].last_seen_ms, 1_000);
}
