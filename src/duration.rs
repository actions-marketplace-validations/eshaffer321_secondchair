//! Linear ASCII human-duration parser (`04 §1.3`).
//!
//! Uses only `std` (no `chrono`, no regexes, no backtracking). Intended to be
//! called strictly on text that already matched an anchored rate-limit template
//! or structured rate-limit metadata (such as `metadata.waitTime`).
//!
//! Rules:
//! - Prefers the first valid duration immediately following `"retry in"`
//!   (priority `3`, early return), then `"wait"` / `"after"` / `"in"`
//!   (priority `2`), then `"for"` (priority `1`), ASCII case-insensitive;
//!   otherwise returns the first valid duration found (priority `0`).
//! - Comma-separated continuations without an explicit `"and"` (e.g. `"1h, 30m"`,
//!   `"1h, 30m, 15s"`) accumulate only when the next unit is strictly smaller
//!   than the previous unit (`Weeks > Days > Hours > Minutes > Seconds`);
//!   otherwise accumulation stops cleanly before the comma without rejecting the
//!   preceding duration, and scanning continues for subsequent clauses.
//! - Non-comma duplicates (`"1h 2h"`, `"5m 10min"`) and explicit `"and"`
//!   duplicates (`"1h and 2h"`, `"1h, and 2h"`) reject the whole compound.
//! - Rejects `0`-second durations, identifiers/decimals/negatives (including
//!   unconditional leading `.` such as `".5m"`), and trailing `_` or Unicode
//!   alphabetic characters after the unit word (e.g. `"10mé"`), while keeping
//!   punctuation boundaries (`"10m."`, `"10m)"`, `"10m—"`) valid.
//! - Uses checked arithmetic and clamps positive results to
//!   [`MAX_HUMAN_DURATION_SECONDS`] (`24 hours` = `86_400` s).

use std::time::Duration;

/// Maximum duration returned by [`parse_human_duration`] (24 hours = `86_400` s).
pub const MAX_HUMAN_DURATION_SECONDS: u64 = 24 * 60 * 60;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Weeks,
    Days,
    Hours,
    Minutes,
    Seconds,
}

impl Unit {
    const fn bit(self) -> u8 {
        match self {
            Self::Weeks => 1 << 0,
            Self::Days => 1 << 1,
            Self::Hours => 1 << 2,
            Self::Minutes => 1 << 3,
            Self::Seconds => 1 << 4,
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Weeks => 4,
            Self::Days => 3,
            Self::Hours => 2,
            Self::Minutes => 1,
            Self::Seconds => 0,
        }
    }

    const fn multiplier_secs(self) -> u64 {
        match self {
            Self::Weeks => 7 * 24 * 60 * 60,
            Self::Days => 24 * 60 * 60,
            Self::Hours => 60 * 60,
            Self::Minutes => 60,
            Self::Seconds => 1,
        }
    }

    fn from_word(word: &[u8]) -> Option<Self> {
        if eq_any_icase(word, &[b"w", b"wk", b"wks", b"week", b"weeks"]) {
            Some(Self::Weeks)
        } else if eq_any_icase(word, &[b"d", b"day", b"days"]) {
            Some(Self::Days)
        } else if eq_any_icase(word, &[b"h", b"hr", b"hrs", b"hour", b"hours"]) {
            Some(Self::Hours)
        } else if eq_any_icase(word, &[b"m", b"min", b"mins", b"minute", b"minutes"]) {
            Some(Self::Minutes)
        } else if eq_any_icase(word, &[b"s", b"sec", b"secs", b"second", b"seconds"]) {
            Some(Self::Seconds)
        } else {
            None
        }
    }
}

/// Parses a human-readable ASCII duration from `input` in `O(n)` time.
///
/// See module-level documentation for preference, rejection, and clamping rules.
#[must_use]
pub fn parse_human_duration(input: &str) -> Option<Duration> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut best: Option<(u8, Duration)> = None;

    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }

        let num_start = i;
        if has_disqualifying_prefix(bytes, num_start) {
            i = skip_digits(bytes, num_start);
            continue;
        }

        let Some((first_val, first_nonzero, first_unit, after_first)) =
            parse_number_unit(input, num_start)
        else {
            i = skip_digits(bytes, num_start);
            continue;
        };

        let cue_priority = preceding_cue_priority(bytes, num_start);
        let mut seen_units = first_unit.bit();
        let mut prev_unit = first_unit;
        let mut duplicate = false;
        let mut any_nonzero = first_nonzero;
        let mut total_secs = 0u64;
        let mut overflowed = false;

        accumulate(
            first_val,
            first_nonzero,
            first_unit,
            &mut total_secs,
            &mut overflowed,
        );

        let mut cursor = after_first;
        while let Some(cont) = find_compound_continuation(bytes, cursor) {
            let Some((val, nonzero, unit, after_next)) =
                parse_number_unit(input, cont.next_num_start)
            else {
                break;
            };
            if cont.had_comma && !cont.had_and && unit.rank() >= prev_unit.rank() {
                break;
            }
            if seen_units & unit.bit() != 0 {
                duplicate = true;
            } else {
                seen_units |= unit.bit();
            }
            prev_unit = unit;
            any_nonzero |= nonzero;
            accumulate(val, nonzero, unit, &mut total_secs, &mut overflowed);
            cursor = after_next;
        }

        i = cursor;

        if duplicate || (!any_nonzero) {
            continue;
        }

        let clamped = if overflowed {
            MAX_HUMAN_DURATION_SECONDS
        } else {
            total_secs.min(MAX_HUMAN_DURATION_SECONDS)
        };
        let duration = Duration::from_secs(clamped);

        if best.is_none_or(|(prio, _)| cue_priority > prio) {
            best = Some((cue_priority, duration));
            if cue_priority == 3 {
                return Some(duration);
            }
        }
    }

    best.map(|(_, d)| d)
}

/// Rejects numbers embedded in identifiers (`v2m`, `sha1s`), decimals (`2.5s`, `.5m`),
/// or negated forms (`-5m`).
fn has_disqualifying_prefix(bytes: &[u8], num_start: usize) -> bool {
    let Some(&prev) = num_start.checked_sub(1).and_then(|idx| bytes.get(idx)) else {
        return false;
    };
    prev.is_ascii_alphabetic() || prev == b'_' || prev == b'-' || prev == b'.'
}

/// Parses `<digits>[horizontal-ws]<unit-word>` starting at `pos`.
///
/// Returns `(Option<u64>, saw_nonzero, Unit, end_index)` where `None` means the
/// positive decimal integer overflowed `u64`.
fn parse_number_unit(input: &str, pos: usize) -> Option<(Option<u64>, bool, Unit, usize)> {
    let bytes = input.as_bytes();
    let num_end = skip_digits(bytes, pos);
    if num_end == pos {
        return None;
    }
    let digits = &bytes[pos..num_end];
    let mut acc: Option<u64> = Some(0);
    let mut saw_nonzero = false;
    for &b in digits {
        let d = u64::from(b - b'0');
        if d != 0 {
            saw_nonzero = true;
        }
        acc = acc
            .and_then(|v| v.checked_mul(10))
            .and_then(|v| v.checked_add(d));
    }

    let ws_end = skip_hws(bytes, num_end);
    let word_start = ws_end;
    let word_end = skip_letters(bytes, word_start);
    if word_end == word_start {
        return None;
    }
    // Reject unit glued to an underscore or trailing Unicode alphabetic char
    // (e.g. `10min_ago`, `10mé`), while allowing `1h30m` (next byte is a digit)
    // and punctuation/symbol boundaries (`10m.`, `10m)`, `10m—`).
    if input
        .get(word_end..)
        .and_then(|tail| tail.chars().next())
        .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
    {
        return None;
    }
    let unit = Unit::from_word(&bytes[word_start..word_end])?;
    Some((acc, saw_nonzero, unit, word_end))
}

fn accumulate(
    val: Option<u64>,
    nonzero: bool,
    unit: Unit,
    total_secs: &mut u64,
    overflowed: &mut bool,
) {
    if !nonzero {
        return;
    }
    let Some(v) = val else {
        *overflowed = true;
        return;
    };
    match v
        .checked_mul(unit.multiplier_secs())
        .and_then(|part| total_secs.checked_add(part))
    {
        Some(sum) => *total_secs = sum,
        None => *overflowed = true,
    }
}

struct CompoundContinuation {
    next_num_start: usize,
    had_comma: bool,
    had_and: bool,
}

/// Checks whether a compound duration continuation (`<ws>`, `,`, `and`, `, and`,
/// or empty for `1h30m`) immediately follows `cursor` and leads to a digit.
fn find_compound_continuation(bytes: &[u8], cursor: usize) -> Option<CompoundContinuation> {
    let mut i = skip_hws(bytes, cursor);
    let mut had_comma = false;
    if bytes.get(i) == Some(&b',') {
        had_comma = true;
        i = skip_hws(bytes, i + 1);
    }
    if bytes.get(i).is_some_and(u8::is_ascii_digit) {
        return Some(CompoundContinuation {
            next_num_start: i,
            had_comma,
            had_and: false,
        });
    }
    // Optional ASCII `and` connector separated from the preceding unit by
    // whitespace or a comma, and followed by horizontal whitespace before digits.
    if (i > cursor || had_comma) && bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        let word_end = skip_letters(bytes, i);
        if bytes[i..word_end].eq_ignore_ascii_case(b"and") {
            let after_and = skip_hws(bytes, word_end);
            if after_and > word_end && bytes.get(after_and).is_some_and(u8::is_ascii_digit) {
                return Some(CompoundContinuation {
                    next_num_start: after_and,
                    had_comma,
                    had_and: true,
                });
            }
        }
    }
    None
}

/// Returns cue priority immediately preceding `num_start` across horizontal
/// whitespace only (no intervening punctuation or newline):
/// - `3` for `"retry in"`
/// - `2` for `"wait"`, `"after"`, or `"in"`
/// - `1` for `"for"`
/// - `0` otherwise
fn preceding_cue_priority(bytes: &[u8], num_start: usize) -> u8 {
    let Some((word1, word1_start)) = prev_word_across_hws(bytes, num_start) else {
        return 0;
    };
    if !has_word_boundary_before(bytes, word1_start) {
        return 0;
    }
    if word1.eq_ignore_ascii_case(b"in") {
        if let Some((word0, word0_start)) = prev_word_across_hws(bytes, word1_start)
            && has_word_boundary_before(bytes, word0_start)
            && word0.eq_ignore_ascii_case(b"retry")
        {
            return 3;
        }
        return 2;
    }
    if eq_any_icase(word1, &[b"wait", b"after"]) {
        2
    } else if word1.eq_ignore_ascii_case(b"for") {
        1
    } else {
        0
    }
}

fn prev_word_across_hws(bytes: &[u8], end: usize) -> Option<(&[u8], usize)> {
    let mut i = end;
    while i > 0 && is_hws(bytes[i - 1]) {
        i -= 1;
    }
    // Require at least one space/tab between cue word and number.
    if i == end {
        return None;
    }
    let word_end = i;
    while i > 0 && bytes[i - 1].is_ascii_alphabetic() {
        i -= 1;
    }
    if i == word_end {
        return None;
    }
    Some((&bytes[i..word_end], i))
}

fn has_word_boundary_before(bytes: &[u8], start: usize) -> bool {
    match start.checked_sub(1).and_then(|idx| bytes.get(idx)) {
        None => true,
        Some(&b) => !(b.is_ascii_alphanumeric() || b == b'_'),
    }
}

fn skip_digits(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i
}

fn skip_letters(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    i
}

fn skip_hws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_hws(bytes[i]) {
        i += 1;
    }
    i
}

const fn is_hws(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

fn eq_any_icase(word: &[u8], candidates: &[&[u8]]) -> bool {
    candidates.iter().any(|c| word.eq_ignore_ascii_case(c))
}
