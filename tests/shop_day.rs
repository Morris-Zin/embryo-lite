//! Tests count days from the day in the shops. The database's own day, `CURRENT_DATE`, is
//! UTC on GitHub. From 17:30 to 24:00 UTC the shops already have the next day, and a test that
//! counts back from `CURRENT_DATE` is one day off.

use std::fs;
use std::path::{Path, PathBuf};

/// Lines that were there before this check and do not sit on the edge of a count of days.
const ALREADY_THERE: &[(&str, &str)] = &[
    (
        "api.rs",
        "SELECT CURRENT_DATE - business_date AS age, -SUM(amount_cents)::BIGINT FROM money_moves",
    ),
    (
        "common/lab.rs",
        "SELECT id, 'product', {PEN}, CURRENT_DATE, 0, 1 FROM photos WHERE NOT waiting ORDER BY id;",
    ),
    (
        "work.rs",
        "let today = t.db.query(\"SELECT (CURRENT_DATE - 2)::TEXT\", |row| {",
    ),
    (
        "work.rs",
        "\"UPDATE orders SET status = 'delivered', business_date = CURRENT_DATE - 40,",
    ),
    (
        "work.rs",
        "closed_on = CURRENT_DATE - 40 WHERE id = {first}\"",
    ),
];

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|end| end == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn tests_count_days_from_the_day_in_the_shops() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut files = Vec::new();
    rust_files(&tests, &mut files);
    let mut found = Vec::new();
    for file in files {
        if file.file_name().is_some_and(|name| name == "shop_day.rs") {
            continue;
        }
        let name = file
            .strip_prefix(&tests)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&file).unwrap();
        for (index, line) in text.lines().enumerate() {
            if !line.to_ascii_uppercase().contains("CURRENT_DATE") {
                continue;
            }
            let known = ALREADY_THERE
                .iter()
                .any(|(known_file, known_line)| *known_file == name && line.contains(known_line));
            if !known {
                found.push(format!("tests/{name}:{}", index + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "count days back from the day in the shops, (now() AT TIME ZONE 'Asia/Yangon')::DATE, \
         not from CURRENT_DATE, which is the database's own day: {found:?}"
    );
}
