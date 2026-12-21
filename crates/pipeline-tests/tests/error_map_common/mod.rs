//! Checks an error-code map in the docs against a program's `#[error_code]` enum.

/// The `(name, message)` of each variant of the source's `#[error_code]` enum, in
/// declaration order. Anchor numbers them from 6000 in that order.
pub fn declared_errors(source: &str) -> Vec<(String, String)> {
    let body = &source[source.find("#[error_code]").expect("no #[error_code]")..];
    let body = &body[body.find('{').unwrap() + 1..body.find("\n}").unwrap()];
    let mut errors = Vec::new();
    let mut message = String::new();
    for line in body.lines().map(str::trim) {
        if line.starts_with('"') || line.starts_with("#[msg(\"") {
            // A message on one line, `#[msg("...")]`, or on its own line inside `#[msg(`.
            let start = line.find('"').unwrap() + 1;
            let end = line.rfind('"').unwrap();
            message = line[start..end].to_string();
        } else if line.ends_with(',') && line.starts_with(|c: char| c.is_ascii_uppercase()) {
            errors.push((
                line.trim_end_matches(',').to_string(),
                std::mem::take(&mut message),
            ));
        }
    }
    errors
}

/// Asserts that the doc's table rows for codes from 6000 list exactly the declared
/// errors, in order, with the right decimal and hex codes, names and messages.
pub fn assert_map_matches(doc: &str, source: &str) {
    let rows: Vec<Vec<&str>> = doc
        .lines()
        .filter(|line| line.starts_with("| 6"))
        .map(|line| line.split('|').map(str::trim).collect())
        .collect();
    let declared = declared_errors(source);
    assert_eq!(
        rows.len(),
        declared.len(),
        "the map has a row for every error"
    );
    for (i, (row, (name, message))) in rows.iter().zip(&declared).enumerate() {
        let code = 6000 + i as u32;
        assert_eq!(row[1], code.to_string(), "row {i}");
        assert_eq!(row[2], format!("{code:#x}"), "{name}");
        assert_eq!(row[3], format!("`{name}`"), "code {code}");
        assert_eq!(row[4], message, "{name}");
        assert!(!row[5].is_empty(), "{name} says when it is raised");
    }
}
