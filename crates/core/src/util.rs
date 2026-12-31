use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Cryptographically secure random bytes from the operating system.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    // The OS generator only fails when the platform itself is broken; carrying on
    // with predictable "random" bytes would be far worse than stopping here.
    getrandom::fill(&mut buf).expect("the operating system's random generator is unavailable");
    buf
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

pub fn new_id() -> String {
    hex(&random_bytes::<16>())
}

/// A random (version 4) UUID in upper case, the form Shazam expects.
pub fn uuid_v4() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b).to_uppercase();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `YYYYMMDD` in UTC, derived from days since the epoch (Hinnant's civil-from-days).
pub fn utc_date_compact() -> String {
    let days = now_ms().div_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}{m:02}{d:02}")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Uniform delay in `[min, max]` seconds.
pub fn jitter(min: f64, max: f64) -> Duration {
    let unit = f64::from(u32::from_le_bytes(random_bytes::<4>())) / f64::from(u32::MAX);
    let secs = min + (max - min).max(0.0) * unit;
    Duration::from_secs_f64(secs.clamp(0.0, 3600.0))
}

/// Exponential backoff with jitter: about 1 s, 3 s, 9 s, … capped at `cap`.
pub fn backoff(attempt: u32, cap: Duration) -> Duration {
    let base = 3f64.powi(attempt.min(10) as i32).min(cap.as_secs_f64());
    jitter(base * 0.7, base * 1.3).min(cap)
}

/// Compare secrets without leaking the position of the first difference.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Cut a string to at most `max` bytes without splitting a character.
pub fn truncate_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Drop query strings and fragments from any URL inside a log line, so logs are safe to
/// share. Signed media URLs carry the user's IP address and short-lived access tokens;
/// YouTube also has a form that puts those in the path.
pub fn redact_urls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find("http") {
        let (before, candidate) = rest.split_at(pos);
        out.push_str(before);
        if !(candidate.starts_with("http://") || candidate.starts_with("https://")) {
            out.push_str("http");
            rest = &candidate[4..];
            continue;
        }
        let end = candidate
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']'))
            .unwrap_or(candidate.len());
        let url = &candidate[..end];
        const MEDIA: &str = ".googlevideo.com/";
        if let Some(at) = url.find(MEDIA) {
            out.push_str(&url[..at + MEDIA.len()]);
            out.push('…');
            rest = &candidate[end..];
            continue;
        }
        match url.find(['?', '#']) {
            Some(q) => {
                out.push_str(&url[..q]);
                out.push_str("?…");
            }
            None => out.push_str(url),
        }
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_817), (2026, 12, 30));
    }

    #[test]
    fn urls_lose_their_query() {
        assert_eq!(
            redact_urls("ERROR: unable to open https://rr3.example.com/play?ip=1.2.3.4&sig=abc (403)"),
            "ERROR: unable to open https://rr3.example.com/play?… (403)"
        );
        assert_eq!(redact_urls("httpx is fine, http too"), "httpx is fine, http too");
        assert_eq!(redact_urls("see https://a.b/c"), "see https://a.b/c");
        assert_eq!(
            redact_urls("GET https://manifest.googlevideo.com/api/manifest/ip/1.2.3.4/sig/abc failed"),
            "GET https://manifest.googlevideo.com/… failed"
        );
    }

    #[test]
    fn uuids_and_comparison() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn truncation_respects_characters() {
        assert_eq!(truncate_bytes("héllo", 2), "h");
        assert_eq!(truncate_bytes("héllo", 3), "hé");
        assert_eq!(truncate_bytes("abc", 9), "abc");
    }

    #[test]
    fn backoff_is_bounded() {
        for attempt in 0..12 {
            assert!(backoff(attempt, Duration::from_secs(20)) <= Duration::from_secs(20));
        }
    }
}
