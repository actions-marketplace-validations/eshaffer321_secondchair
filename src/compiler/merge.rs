//! Canonical `[overrides.<vendor>]` recursive deep-merge and deterministic
//! rule-ID derivation (`02 §3`, `02 §6.1`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::config::ReviewRuleConfig;
use crate::error::ValidationError;

/// Maximum byte length of a validated or derived review rule ID
/// (`^[a-z0-9][a-z0-9-]{0,62}$`).
pub const MAX_RULE_ID_LEN: usize = 63;

/// Fallback slug when a rule name contains no ASCII alphanumeric characters.
pub const FALLBACK_RULE_ID: &str = "rule";

/// Recursively merges `overlay` into `base` in place (`02 §6.1`).
///
/// - When both `base[k]` and `overlay[k]` are JSON objects
///   (`serde_json::Value::Object`, backed by `BTreeMap` because `preserve_order`
///   is disabled), their entries merge recursively.
/// - Scalars, arrays, and mismatched value kinds replace `base[k]` outright.
///   Because TOML has no native `null`, there is no `null`-deletion convention.
pub fn deep_merge_map(base: &mut Map<String, Value>, overlay: &Map<String, Value>) {
    for (key, overlay_val) in overlay {
        match (base.get_mut(key), overlay_val) {
            (Some(Value::Object(base_obj)), Value::Object(overlay_obj)) => {
                deep_merge_map(base_obj, overlay_obj);
            }
            _ => {
                base.insert(key.clone(), overlay_val.clone());
            }
        }
    }
}

/// Recursively merges `overlay` onto `base` in place.
///
/// Delegates to [`deep_merge_map`] when both values are [`Value::Object`];
/// otherwise replaces `*base` outright.
pub fn deep_merge_value(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base_obj), Value::Object(overlay_obj)) => {
            deep_merge_map(base_obj, overlay_obj);
        }
        (slot, other) => {
            *slot = other.clone();
        }
    }
}

/// Returns `true` if `id` matches `^[a-z0-9][a-z0-9-]{0,62}$`.
#[must_use]
pub fn is_valid_rule_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= MAX_RULE_ID_LEN
        && matches!(first, b'a'..=b'z' | b'0'..=b'9')
        && rest
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// Converts a rule `name` into a deterministic lowercase ASCII kebab-case slug
/// matching `^[a-z0-9][a-z0-9-]{0,62}$`.
///
/// Consecutive non-ASCII-alphanumeric characters collapse into a single `-`,
/// leading and trailing `-` are omitted, and the slug is truncated to at most
/// [`MAX_RULE_ID_LEN`] bytes without leaving a trailing `-`. Names with no
/// ASCII alphanumeric characters fall back to [`FALLBACK_RULE_ID`] (`"rule"`).
#[must_use]
pub fn slugify_rule_name(name: &str) -> String {
    let mut slug = String::with_capacity(name.len().min(MAX_RULE_ID_LEN));
    let mut pending_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                if slug.len() + 1 >= MAX_RULE_ID_LEN {
                    break;
                }
                slug.push('-');
            }
            if slug.len() >= MAX_RULE_ID_LEN {
                break;
            }
            slug.push(ch.to_ascii_lowercase());
            pending_dash = false;
        } else if !slug.is_empty() {
            pending_dash = true;
        }
    }
    if slug.is_empty() {
        slug.push_str(FALLBACK_RULE_ID);
    }
    slug
}

/// Validates explicit rule IDs and derives deterministic kebab-case IDs for
/// rules that omit `id` (`02 §3`, `02 §6.3`).
///
/// Runs in two passes so an auto-derived ID can never shadow a later explicit
/// `id`:
/// 1. Validate every explicit `rule.id` against [`is_valid_rule_id`] and reject
///    duplicate explicit IDs with [`ValidationError::DuplicateReviewRuleId`].
/// 2. Assign each remaining rule's slugified `name`, appending `-2`, `-3`, … on
///    collision while keeping every resulting ID `<= 63` bytes (trimming any
///    trailing `-` before the suffix) and strictly matching
///    `^[a-z0-9][a-z0-9-]{0,62}$`.
pub fn resolve_rule_ids(rules: &[ReviewRuleConfig]) -> Result<Vec<String>, ValidationError> {
    let mut used = BTreeSet::new();
    for (index, rule) in rules.iter().enumerate() {
        if let Some(ref id) = rule.id {
            if !is_valid_rule_id(id) {
                return Err(ValidationError::InvalidReviewRuleId { index });
            }
            if !used.insert(id.clone()) {
                return Err(ValidationError::DuplicateReviewRuleId { id: id.clone() });
            }
        }
    }

    let mut resolved = Vec::with_capacity(rules.len());
    let mut next_suffix: BTreeMap<String, u64> = BTreeMap::new();
    for rule in rules {
        if let Some(ref id) = rule.id {
            resolved.push(id.clone());
            continue;
        }
        let base = slugify_rule_name(&rule.name);
        if used.insert(base.clone()) {
            resolved.push(base);
            continue;
        }
        let mut suffix_num = next_suffix.get(&base).copied().unwrap_or(2);
        loop {
            let suffix = format!("-{suffix_num}");
            let max_prefix = MAX_RULE_ID_LEN - suffix.len();
            // `base` is pure ASCII and begins with `[a-z0-9]`, so slicing on
            // `max_prefix` and trimming trailing `-` always leaves >= 1 byte.
            let prefix = base[..base.len().min(max_prefix)].trim_end_matches('-');
            let candidate = format!("{prefix}{suffix}");
            let next = suffix_num
                .checked_add(1)
                .expect("rule count cannot exceed u64::MAX");
            if used.insert(candidate.clone()) {
                next_suffix.insert(base, next);
                resolved.push(candidate);
                break;
            }
            suffix_num = next;
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::RuleSeverity;

    fn rule(id: Option<&str>, name: &str) -> ReviewRuleConfig {
        ReviewRuleConfig {
            id: id.map(str::to_owned),
            name: name.to_owned(),
            instruction: "check".to_owned(),
            paths: Vec::new(),
            exclude: Vec::new(),
            severity: RuleSeverity::Medium,
        }
    }

    #[test]
    fn deep_merge_recurses_objects_and_replaces_arrays_and_scalars() {
        let mut base = json!({
            "language": "en-US",
            "reviews": {
                "profile": "chill",
                "auto_review": {
                    "enabled": false,
                    "drafts": false
                },
                "path_filters": ["!dist/**"]
            },
            "flag": true,
            "replace_obj_with_scalar": { "a": 1 },
            "replace_scalar_with_obj": "old"
        });
        let overlay = json!({
            "reviews": {
                "collapse_walkthrough": true,
                "auto_review": {
                    "drafts": true
                },
                "path_filters": ["!vendor/**", "!target/**"]
            },
            "flag": false,
            "replace_obj_with_scalar": 42,
            "replace_scalar_with_obj": { "b": 2 },
            "added": "new"
        });
        deep_merge_value(&mut base, &overlay);
        assert_eq!(
            base,
            json!({
                "added": "new",
                "flag": false,
                "language": "en-US",
                "replace_obj_with_scalar": 42,
                "replace_scalar_with_obj": { "b": 2 },
                "reviews": {
                    "auto_review": {
                        "drafts": true,
                        "enabled": false
                    },
                    "collapse_walkthrough": true,
                    "path_filters": ["!vendor/**", "!target/**"],
                    "profile": "chill"
                }
            })
        );
    }

    #[test]
    fn deep_merge_preserves_deterministic_key_order_independent_of_insertion() {
        let mut forward = Map::new();
        forward.insert("a".to_owned(), json!(1));
        forward.insert("m".to_owned(), json!(2));
        let mut fwd_overlay = Map::new();
        fwd_overlay.insert("b".to_owned(), json!(3));
        fwd_overlay.insert("z".to_owned(), json!(4));
        deep_merge_map(&mut forward, &fwd_overlay);

        let mut reverse = Map::new();
        reverse.insert("m".to_owned(), json!(2));
        reverse.insert("a".to_owned(), json!(1));
        let mut rev_overlay = Map::new();
        rev_overlay.insert("z".to_owned(), json!(4));
        rev_overlay.insert("b".to_owned(), json!(3));
        deep_merge_map(&mut reverse, &rev_overlay);

        let s_fwd = serde_json::to_string(&Value::Object(forward)).unwrap();
        let s_rev = serde_json::to_string(&Value::Object(reverse)).unwrap();
        assert_eq!(s_fwd, r#"{"a":1,"b":3,"m":2,"z":4}"#);
        assert_eq!(s_fwd, s_rev);
    }

    #[test]
    fn rule_id_validation_slugification_and_collision_suffixing() {
        assert_eq!(
            slugify_rule_name("No unchecked SQL drops"),
            "no-unchecked-sql-drops"
        );
        assert_eq!(slugify_rule_name("  Foo__Bar / Baz! "), "foo-bar-baz");
        assert_eq!(slugify_rule_name("!!!"), "rule");
        assert_eq!(slugify_rule_name("日本語ルール"), "rule");

        let exact_63 = "a".repeat(63);
        assert_eq!(slugify_rule_name(&format!("{exact_63}xyz")), exact_63);
        let dash_at_63 = format!("{}-b", "a".repeat(62));
        assert_eq!(slugify_rule_name(&dash_at_63), "a".repeat(62));

        for valid in ["a", "0", "no-sql-drops", "a--b", "a-", exact_63.as_str()] {
            assert!(is_valid_rule_id(valid), "expected valid: {valid:?}");
        }
        for invalid in ["", "-a", "A", "a_b", "a.b", "a b", "a/b", &"a".repeat(64)] {
            assert!(!is_valid_rule_id(invalid), "expected invalid: {invalid:?}");
        }

        // Duplicate derived names + collision with a later explicit ID.
        let rules = vec![
            rule(None, "No SQL drops"),
            rule(Some("no-sql-drops"), "Explicit"),
            rule(Some("no-sql-drops-2"), "Explicit two"),
            rule(None, "No SQL drops"),
        ];
        assert_eq!(
            resolve_rule_ids(&rules).unwrap(),
            vec![
                "no-sql-drops-3",
                "no-sql-drops",
                "no-sql-drops-2",
                "no-sql-drops-4",
            ]
        );

        // 63-char base truncation stays within 63 bytes and strips trailing `-` before suffix.
        let dash_boundary = format!("{}-end", "a".repeat(60));
        let long_rules = vec![
            rule(None, &dash_boundary),
            rule(None, &dash_boundary),
            rule(None, &dash_boundary),
        ];
        let ids = resolve_rule_ids(&long_rules).unwrap();
        assert_eq!(ids.len(), 3);
        for id in &ids {
            assert!(id.len() <= MAX_RULE_ID_LEN, "too long: {id}");
            assert!(is_valid_rule_id(id), "invalid: {id}");
            assert!(!id.contains("--"), "unexpected double dash: {id}");
        }
        assert_eq!(ids[0], format!("{}-en", "a".repeat(60)));
        assert_eq!(ids[1], format!("{}-2", "a".repeat(60)));
        assert_eq!(ids[2], format!("{}-3", "a".repeat(60)));

        // Duplicate explicit IDs fail.
        let dup = resolve_rule_ids(&[rule(Some("dup"), "A"), rule(Some("dup"), "B")]).unwrap_err();
        assert_eq!(
            dup,
            ValidationError::DuplicateReviewRuleId {
                id: "dup".to_owned()
            }
        );

        // Invalid explicit ID fails without echoing raw value.
        let sentinel = "SECRET_UPPER_TOKEN";
        let bad = resolve_rule_ids(&[rule(Some(sentinel), "A")]).unwrap_err();
        assert_eq!(bad, ValidationError::InvalidReviewRuleId { index: 0 });
        assert!(!format!("{bad} | {bad:?}").contains(sentinel));
    }
}
