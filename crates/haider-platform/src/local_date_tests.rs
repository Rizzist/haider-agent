#![allow(clippy::unwrap_used)]
//! Civil-date sampling tests (`docs/design/dated-workspace-v1.md` §1, C5).

use super::{CivilDateSample, civil_from_unix_days, sample_with_offset};

#[test]
fn civil_from_unix_days_pins_known_dates() {
    assert_eq!(civil_from_unix_days(0), (1970, 1, 1));
    assert_eq!(civil_from_unix_days(-1), (1969, 12, 31));
    // 2026-09-13 is Unix day 20_709 (2026-01-01 = 20_454, +255).
    assert_eq!(civil_from_unix_days(20_709), (2026, 9, 13));
    assert_eq!(civil_from_unix_days(19_723), (2024, 1, 1));
    assert_eq!(civil_from_unix_days(19_722), (2023, 12, 31));
}

#[test]
fn offset_shifts_the_civil_date_at_local_midnight() {
    // 2026-09-12T23:30:00Z.
    let utc_ms = (20_708u64 * 86_400 + 23 * 3600 + 30 * 60) * 1000;
    // UTC frame: still the 12th.
    assert_eq!(
        sample_with_offset(utc_ms, 0),
        CivilDateSample {
            year: 2026,
            month: 9,
            day: 12,
            utc_ms,
            offset_seconds: 0,
        }
    );
    // One hour east: past local midnight, the 13th.
    assert_eq!(sample_with_offset(utc_ms, 3600).day, 13);
    // West of UTC stays on the 12th even at 00:30Z the next day.
    let next_ms = (20_709u64 * 86_400 + 30 * 60) * 1000;
    let sample = sample_with_offset(next_ms, -5 * 3600);
    assert_eq!((sample.year, sample.month, sample.day), (2026, 9, 12));
}

#[test]
fn rollover_happens_exactly_at_local_midnight() {
    let offset = 2 * 3600; // two hours east
    // One millisecond before local midnight of 2026-09-13.
    let before_ms = (20_709u64 * 86_400 - u64::try_from(offset).unwrap()) * 1000 - 1;
    let after_ms = before_ms + 1;
    assert_eq!(sample_with_offset(before_ms, offset).day, 12);
    assert_eq!(sample_with_offset(after_ms, offset).day, 13);
}

#[test]
fn live_samples_agree_with_pure_math() {
    let local = super::sample_local_civil_date().unwrap();
    let recomputed = sample_with_offset(local.utc_ms, local.offset_seconds);
    assert_eq!(
        (local.year, local.month, local.day),
        (recomputed.year, recomputed.month, recomputed.day)
    );
    let utc = super::sample_utc_civil_date().unwrap();
    assert_eq!(utc.offset_seconds, 0);
    // Offsets are whole minutes within ±26 h (extreme real zones are ±14 h).
    assert_eq!(local.offset_seconds % 60, 0);
    assert!(local.offset_seconds.abs() <= 26 * 3600);
}

#[test]
fn local_reset_offset_remains_available_in_multithreaded_clients()
-> Result<(), Box<dyn std::error::Error>> {
    let timestamp = 1_700_000_300;
    let expected = super::local_offset_at_seconds(timestamp)?;
    let sampled = std::thread::spawn(move || super::local_offset_at_seconds(timestamp))
        .join()
        .map_err(|_| std::io::Error::other("offset client thread panicked"))??;
    assert_eq!(sampled, expected);
    Ok(())
}

#[test]
#[cfg(windows)]
fn unrepresentable_reset_instant_has_an_explicit_offset_failure() {
    assert_eq!(
        super::local_offset_at_seconds(u64::MAX),
        Err(super::CivilDateError::OffsetUnavailable)
    );
}

/// Windows (compile-only on the macOS dev host; executed only on native
/// Windows): the per-instant offset resolves for instants on both sides of
/// a northern and a southern DST season, and each answer is a plausible
/// zone offset (within ±14h, whole quarter hours). The runner's zone may
/// have no DST, so equal offsets are allowed.
#[cfg(windows)]
#[test]
fn windows_resolves_plausible_per_instant_offsets() {
    for instant in [
        1_768_435_200, // 2026-01-15T00:00Z
        1_784_073_600, // 2026-07-15T00:00Z
        1_793_512_740, // 2026-11-01T05:59Z (US fall-back minus 1 min)
        1_793_512_800, // 2026-11-01T06:00Z (US fall-back)
        1_775_354_400, // 2026-04-05T02:00Z (AU fall-back)
    ] {
        let offset = super::local_utc_offset_seconds(instant).unwrap();
        assert!(offset.abs() <= 14 * 3600, "{instant}: {offset}");
        assert_eq!(offset % 900, 0, "{instant}: {offset}");
    }
}
