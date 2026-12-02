//! Monotonic Crockford-Base32 ULID generator (26 uppercase ASCII characters).
//!
//! A ULID packs a 48-bit Unix-millisecond timestamp in its first 10 characters
//! and 80 bits of randomness in the remaining 16 characters, encoded with
//! Crockford's Base32 alphabet (`0-9A-HJKMNP-TV-Z`). Because the alphabet is
//! in ASCII order and the timestamp sits in the most-significant bits, string
//! order is creation-time order.
//!
//! Monotonicity within the same millisecond: a process-wide state increments
//! the 80-bit random payload by 1 whenever `new_id` is called again in the
//! same millisecond (or if the wall clock steps backward by a sub-millisecond
//! jitter), so two ids generated on the same node in one millisecond still
//! sort in call order. If the 80-bit random payload would overflow (after
//! `2^80` calls in one millisecond), the timestamp advances by 1 ms and draws
//! fresh randomness.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::RngCore;

/// Crockford's Base32 alphabet (32 ASCII characters in lexicographical order;
/// excludes I, L, O, U).
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Length of a canonical ULID string.
pub const ULID_LEN: usize = 26;

struct State {
    last_ms: u64,
    last_rand: u128,
}

static STATE: Mutex<State> = Mutex::new(State {
    last_ms: 0,
    last_rand: 0,
});

const MAX_48_BIT: u64 = (1u64 << 48) - 1;
const MAX_80_BIT: u128 = (1u128 << 80) - 1;

/// Generates a fresh 26-character monotonic ULID string.
pub fn new_id() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        .min(MAX_48_BIT);
    new_at(now_ms)
}

/// Generates a monotonic ULID at `now_ms` (Unix milliseconds).
fn new_at(now_ms: u64) -> String {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let (ms, rand80) = if now_ms > guard.last_ms {
        let r = random_80();
        guard.last_ms = now_ms;
        guard.last_rand = r;
        (now_ms, r)
    } else if guard.last_rand < MAX_80_BIT {
        guard.last_rand += 1;
        (guard.last_ms, guard.last_rand)
    } else {
        let next_ms = (guard.last_ms + 1).min(MAX_48_BIT);
        let r = random_80();
        guard.last_ms = next_ms;
        guard.last_rand = r;
        (next_ms, r)
    };
    drop(guard);
    encode(ms, rand80)
}

fn random_80() -> u128 {
    let mut bytes = [0u8; 10];
    rand::rng().fill_bytes(&mut bytes);
    let mut value = 0u128;
    for byte in bytes {
        value = (value << 8) | u128::from(byte);
    }
    value
}

/// Encodes a 48-bit millisecond timestamp and an 80-bit random integer into a
/// 26-character Crockford Base32 ULID.
pub fn encode(ms: u64, rand80: u128) -> String {
    let value: u128 = ((u128::from(ms & MAX_48_BIT)) << 80) | (rand80 & MAX_80_BIT);
    let mut out = [b'0'; ULID_LEN];
    // 26 chars * 5 bits = 130 bits; the top 2 bits of the first char are 0 for
    // a 128-bit ULID.
    let mut v = value;
    for idx in (0..ULID_LEN).rev() {
        out[idx] = ALPHABET[(v & 0x1f) as usize];
        v >>= 5;
    }
    // `ALPHABET` is pure ASCII.
    String::from_utf8(out.to_vec()).unwrap_or_default()
}

/// Normalizes a user-supplied id or ULID prefix for prefix/exact matching:
/// trims whitespace and uppercases ASCII letters (since canonical ULIDs use
/// uppercase Crockford Base32), rejecting empty strings or wildcard characters.
pub fn normalize_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

/// Computes the exclusive upper bound for a range scan `col >= prefix AND col < upper`.
/// Returns `None` if `prefix` is empty or all `\x7f`.
pub fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(&last) = bytes.last() {
        if last < 0x7f {
            let len = bytes.len();
            bytes[len - 1] = last + 1;
            return String::from_utf8(bytes).ok();
        }
        bytes.pop();
    }
    None
}

/// Escapes `%`, `_`, and `\` for a SQL `LIKE ? ESCAPE '\'` pattern and appends
/// a trailing `%` for prefix matching.
pub fn like_prefix_pattern(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 4);
    for ch in prefix.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ulids_are_26_crockford_chars_and_strictly_monotonic() {
        let mut prev = String::new();
        for _ in 0..256 {
            let id = new_id();
            assert_eq!(id.len(), ULID_LEN);
            assert!(
                id.bytes().all(|b| ALPHABET.contains(&b)),
                "unexpected alphabet in {id}"
            );
            assert!(id > prev, "expected {id} > {prev}");
            prev = id;
        }
    }

    #[test]
    fn same_millisecond_increments_random_part_monotonically() {
        let a = new_at(1_800_000_000_000);
        let b = new_at(1_800_000_000_000);
        let c = new_at(1_800_000_000_000);
        assert_eq!(&a[..10], &b[..10], "same 10-char timestamp prefix");
        assert!(a < b && b < c, "{a} < {b} < {c}");
    }

    #[test]
    fn normalize_prefix_uppercases_and_rejects_wildcards_and_empties() {
        assert_eq!(normalize_prefix(""), None);
        assert_eq!(normalize_prefix("   "), None);
        assert_eq!(normalize_prefix("01J%"), None);
        assert_eq!(
            normalize_prefix(" 01jabcdef_1 "),
            Some("01JABCDEF_1".to_string())
        );
        assert_eq!(prefix_upper_bound("01JABC"), Some("01JABD".to_string()));
        assert_eq!(like_prefix_pattern("cli_live"), "cli\\_live%");
    }
}
