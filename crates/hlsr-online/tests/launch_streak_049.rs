//! Серия дней запуска против 0.4.9: фикстура `launch-streak-049.json` — серия дней с рекордом.
//! Серия здесь — в поясе UTC (смещение 0); остальные пояса фикстуры проверяет
//! `profile_model.rs` дочерними процессами с `TZ` (только Unix).

mod support;

use hlsr_online::profile::launch_streak::{self, DayZone};
use serde_json::{Value, json};
use support::{Mismatches, fixture, items, str_of};

#[test]
fn file_name_matches_0_4_9() {
    let fixture = fixture("launch-streak-049.json");
    assert_eq!(fixture["STREAK_FILE"], launch_streak::FILE_NAME);
}

/// Сценарий серии из фикстуры в заданном поясе: `record`, `stats`, запись файла, снимок папки.
fn streak_scenario(section: &Value, zone: DayZone, mismatches: &mut Mismatches) {
    let tz = str_of(&section["tz"]);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("data");
    for (step, expected) in items(&section["steps"])
        .iter()
        .zip(items(&section["results"]))
    {
        let now = step["now"].as_i64().unwrap_or(0);
        let actual = match str_of(&step["op"]) {
            "record" => json!(launch_streak::record_in_zone(&dir, now, zone)),
            "stats" => launch_streak::stats_in_zone(&dir, now, zone),
            "files" => support::files(root),
            _ => {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(launch_streak::FILE_NAME), str_of(&step["utf8"])).unwrap();
                Value::Null
            }
        };
        mismatches.check(&actual, expected, format!("{tz}: {step}"));
    }
}

#[test]
fn launch_streak_matches_0_4_9_in_utc() {
    let fixture = fixture("launch-streak-049.json");
    let section = items(&fixture["streak"])
        .iter()
        .find(|section| section["tz"] == "UTC")
        .unwrap();
    let mut mismatches = Mismatches::default();
    streak_scenario(section, DayZone::Fixed(0), &mut mismatches);
    mismatches.finish("серия дней");
}
