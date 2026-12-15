//! Notes work that took far longer than it should. A line has the operation, a name the operation ran for (a harness, a
//! git command, an API route), how long it took and a count, never a path, prompt, title or address. Each (operation,
//! name) is noted at most once a minute.
//!
//! KAIROS_SLOW_MS sets the line in milliseconds (1000 without it), 0 notes every call and "off" turns it off.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::diag::diag;

const DEFAULT_MS: u64 = 1000;
const QUIET: Duration = Duration::from_secs(60);

fn line() -> Option<Duration> {
    static LINE: OnceLock<Option<Duration>> = OnceLock::new();
    *LINE.get_or_init(|| match std::env::var("KAIROS_SLOW_MS") {
        Ok(v) if v.eq_ignore_ascii_case("off") => None,
        Ok(v) => Some(Duration::from_millis(v.trim().parse().unwrap_or(DEFAULT_MS))),
        Err(_) => Some(Duration::from_millis(DEFAULT_MS)),
    })
}

type Last = HashMap<(&'static str, String), (Option<Instant>, u32)>;

/// `count` is how many items the operation handled, where that means something.
pub fn note_n(what: &'static str, name: &str, started: Instant, count: usize) {
    let Some(line) = line() else { return };
    let took = started.elapsed();
    if took < line {
        return;
    }
    let mut skipped = 0;
    if !line.is_zero() {
        static LAST: Mutex<Option<Last>> = Mutex::new(None);
        let Ok(mut last) = LAST.lock() else { return };
        let (at, held) = last.get_or_insert_with(HashMap::new).entry((what, name.to_string())).or_insert((None, 0));
        if at.is_some_and(|t| t.elapsed() < QUIET) {
            *held += 1;
            return;
        }
        (*at, skipped) = (Some(Instant::now()), std::mem::take(held));
    }
    let items = if count > 0 { format!(", {count} items") } else { String::new() };
    let more = if skipped > 0 { format!(", {skipped} more since") } else { String::new() };
    diag!("kairosd: slow {what} {name}: {} ms{items}{more}", took.as_millis());
}

pub fn note(what: &'static str, name: &str, started: Instant) {
    note_n(what, name, started, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fast_call_costs_nothing_and_says_nothing() {
        let t = Instant::now();
        for _ in 0..1000 {
            note_n("test_op", "fast", Instant::now(), 1);
        }
        assert!(t.elapsed() < Duration::from_millis(100));
    }
}
