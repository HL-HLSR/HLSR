//! Затычка: в открытом исходнике список профиля пуст, сводка — нули.
//! Статистика игр для профиля (`best_game`, `total_launches`) — настоящая.

use crate::js_value::{entries, field, to_number};
use hlsr_core::js;
use serde_json::{Value, json};

/// `{unlocked, total, percent}`: в затычке — нули.
pub fn summarize(_list: &[Value]) -> Value {
    json!({"unlocked": 0, "total": 0, "percent": 0})
}

/// `games[id] && Number(games[id][key])`: ложная запись — сама запись (`NaN` у не-числа).
fn stat(entry: &Value, key: &str) -> f64 {
    if js::truthy(entry) {
        to_number(field(Some(entry), key))
    } else {
        match entry {
            Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
            _ => f64::NAN,
        }
    }
}

/// `totalLaunches(games)`.
pub fn total_launches(games: &Value) -> f64 {
    entries(Some(games))
        .into_iter()
        .map(|(_, entry)| stat(entry, "launchCount"))
        .filter(|count| count.is_finite() && *count > 0.0)
        .sum()
}

/// `bestGame(games)`: игра с наибольшим временем (первая из равных).
pub fn best_game(games: &Value) -> Option<(String, f64)> {
    let mut best: Option<(String, f64)> = None;
    for (game_id, entry) in entries(Some(games)) {
        let seconds = stat(entry, "totalPlaySeconds");
        if !seconds.is_finite() || seconds <= 0.0 {
            continue;
        }
        if best.as_ref().is_none_or(|(_, top)| seconds > *top) {
            best = Some((game_id, seconds));
        }
    }
    best
}
