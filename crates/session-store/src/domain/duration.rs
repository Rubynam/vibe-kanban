//! Time-in-status buckets, the same ones the session card uses.

use chrono::Duration;
use serde::Serialize;

/// How long a session has been in its current status. A boundary value
/// belongs to the upper bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum DurationBucket {
    #[serde(rename = "<1m")]
    Lt1m,
    #[serde(rename = "1-5m")]
    M1To5,
    #[serde(rename = "5-15m")]
    M5To15,
    #[serde(rename = "15-60m")]
    M15To60,
    #[serde(rename = "1-4h")]
    H1To4,
    #[serde(rename = ">4h")]
    Gt4h,
}

impl DurationBucket {
    /// Negative durations (clock skew between hosts) count as `<1m`.
    pub fn of(elapsed: Duration) -> Self {
        // `num_seconds` truncates toward zero, so 59.999 s stays below 60.
        match elapsed.num_seconds() {
            ..60 => Self::Lt1m,
            60..300 => Self::M1To5,
            300..900 => Self::M5To15,
            900..3_600 => Self::M15To60,
            3_600..14_400 => Self::H1To4,
            14_400.. => Self::Gt4h,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DurationBucket::*, *};

    /// CT-U-04
    #[test]
    fn boundaries_belong_to_the_upper_bucket() {
        let cases = [
            (60, Lt1m, M1To5),
            (5 * 60, M1To5, M5To15),
            (15 * 60, M5To15, M15To60),
            (60 * 60, M15To60, H1To4),
            (4 * 60 * 60, H1To4, Gt4h),
        ];
        for (secs, below, at) in cases {
            let boundary = Duration::seconds(secs);
            assert_eq!(
                DurationBucket::of(boundary - Duration::milliseconds(1)),
                below
            );
            assert_eq!(DurationBucket::of(boundary), at);
        }
        assert_eq!(DurationBucket::of(Duration::zero()), Lt1m);
        assert_eq!(DurationBucket::of(Duration::seconds(-90)), Lt1m);
        assert_eq!(DurationBucket::of(Duration::days(400)), Gt4h);
    }

    #[test]
    fn wire_names() {
        let names = [Lt1m, M1To5, M5To15, M15To60, H1To4, Gt4h].map(|b| {
            serde_json::to_value(b)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        });
        assert_eq!(names, ["<1m", "1-5m", "5-15m", "15-60m", "1-4h", ">4h"]);
    }
}
