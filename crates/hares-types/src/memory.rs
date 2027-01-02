//! Diagnostic process-memory measurements.
//!
//! [`ProcessMemory`] is a point-in-time diagnostic view of the process's
//! resident memory, not an accounting primitive: it is read only when a
//! caller asks for it and never drives admission or budget decisions.

/// The process's resident memory at the time of a measurement.
///
/// On Linux both fields come from a single read of `/proc/self/status`
/// (`VmRSS` and `VmHWM`), converted from KiB to bytes with checked
/// arithmetic. A read or parse failure yields `None` for the affected field,
/// never `0`, which would read as a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProcessMemory {
    /// The current resident set size in bytes, when measurable.
    pub rss_bytes: Option<u64>,
    /// The peak resident set size in bytes (`VmHWM`), when measurable.
    pub peak_rss_bytes: Option<u64>,
    /// The measurement source: `"linux-proc-status"` on Linux or
    /// `"unavailable"` where the platform provides no measurement.
    pub source: &'static str,
}

/// Reads the process's current and peak resident memory.
///
/// On Linux this reads `/proc/self/status` once. A read error logs a warning
/// and returns both fields as `None`; a missing, malformed, or overflowing
/// field logs a warning naming the field and returns that field as `None`.
/// Off Linux both fields are `None` and the source is `"unavailable"`.
#[must_use]
pub fn process_memory() -> ProcessMemory {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string("/proc/self/status") {
            Ok(status) => {
                let (rss_bytes, peak_rss_bytes) = parse_proc_status_memory(&status);
                ProcessMemory {
                    rss_bytes,
                    peak_rss_bytes,
                    source: "linux-proc-status",
                }
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "could not read /proc/self/status; process memory is unavailable",
                );
                ProcessMemory {
                    rss_bytes: None,
                    peak_rss_bytes: None,
                    source: "linux-proc-status",
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        ProcessMemory {
            rss_bytes: None,
            peak_rss_bytes: None,
            source: "unavailable",
        }
    }
}

/// Parses both memory fields from `/proc/self/status` content.
///
/// Each field is parsed independently so one malformed line does not discard
/// the other measurement.
#[cfg(target_os = "linux")]
fn parse_proc_status_memory(status: &str) -> (Option<u64>, Option<u64>) {
    let rss = parse_status_field(status, "VmRSS:");
    let peak = parse_status_field(status, "VmHWM:");
    let rss_bytes = match rss {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::warn!(field = "VmRSS", error = %error, "could not read process memory field");
            None
        }
    };
    let peak_rss_bytes = match peak {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::warn!(field = "VmHWM", error = %error, "could not read process memory field");
            None
        }
    };
    (rss_bytes, peak_rss_bytes)
}

/// Parses one `/proc/self/status` field (`"VmRSS:"` or `"VmHWM:"`) and
/// converts KiB to bytes with checked multiplication.
#[cfg(target_os = "linux")]
fn parse_status_field(status: &str, prefix: &str) -> Result<u64, String> {
    let Some(line) = status.lines().find(|line| line.starts_with(prefix)) else {
        return Err(format!("{prefix} line missing from /proc/self/status"));
    };
    let rest = line
        .strip_prefix(prefix)
        .expect("the line was found by its prefix")
        .trim();
    let mut tokens = rest.split_whitespace();
    let value = tokens
        .next()
        .ok_or_else(|| format!("{prefix} line carries no value"))?;
    let unit = tokens
        .next()
        .ok_or_else(|| format!("{prefix} line carries no unit, expected `kB`"))?;
    if unit != "kB" {
        return Err(format!(
            "{prefix} line carries unexpected unit `{unit}`, expected `kB`"
        ));
    }
    if let Some(trailing) = tokens.next() {
        return Err(format!(
            "{prefix} line carries trailing content `{trailing}` after `kB`"
        ));
    }
    let kib = value
        .parse::<u64>()
        .map_err(|error| format!("could not parse {prefix} value `{value}` as KiB: {error}"))?;
    let bytes = kib
        .checked_mul(1024)
        .ok_or_else(|| format!("{prefix} value {kib} KiB overflows bytes"))?;
    Ok(bytes)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{parse_proc_status_memory, parse_status_field};

    #[test]
    fn parses_valid_rss_and_peak_from_status_text() {
        let status = "Name:\tpython\n\
                      VmPeak:\t  100000 kB\n\
                      VmRSS:\t   12345 kB\n\
                      VmHWM:\t   23456 kB\n";
        assert_eq!(
            parse_proc_status_memory(status),
            (Some(12_345 * 1024), Some(23_456 * 1024))
        );
        assert_eq!(parse_status_field(status, "VmRSS:"), Ok(12_345 * 1024));
        assert_eq!(parse_status_field(status, "VmHWM:"), Ok(23_456 * 1024));
    }

    #[test]
    fn missing_field_is_an_error_and_the_other_field_still_parses() {
        let status = "VmRSS:\t   1024 kB\n";
        let (rss, peak) = parse_proc_status_memory(status);
        assert_eq!(rss, Some(1024 * 1024));
        assert_eq!(peak, None);
        let error = parse_status_field(status, "VmHWM:")
            .expect_err("the missing VmHWM line must be reported");
        assert!(error.contains("VmHWM"), "{error}");
    }

    #[test]
    fn malformed_field_is_an_error_and_yields_none() {
        let status = "VmRSS:\t not-a-number kB\nVmHWM:\t 2048 kB\n";
        let (rss, peak) = parse_proc_status_memory(status);
        assert_eq!(rss, None);
        assert_eq!(peak, Some(2048 * 1024));
        let malformed = "VmRSS:\t 1234 MB\n";
        let error = parse_status_field(malformed, "VmRSS:")
            .expect_err("an unexpected unit must be refused");
        assert!(error.contains("unexpected unit"), "{error}");
        let empty = "VmRSS:\n";
        let error =
            parse_status_field(empty, "VmRSS:").expect_err("a missing value must be reported");
        assert!(error.contains("no value"), "{error}");
        let missing_unit = "VmRSS:\t 1234\n";
        let error = parse_status_field(missing_unit, "VmRSS:")
            .expect_err("a missing unit must be reported");
        assert!(error.contains("expected `kB`"), "{error}");
        let trailing = "VmRSS:\t 1234 kB trailing\n";
        let error =
            parse_status_field(trailing, "VmRSS:").expect_err("trailing content must be reported");
        assert!(error.contains("trailing content"), "{error}");
    }

    #[test]
    fn overflow_is_refused_with_checked_conversion() {
        let overflow = format!("VmHWM:\t {} kB\n", u64::MAX);
        let error =
            parse_status_field(&overflow, "VmHWM:").expect_err("KiB overflow must be refused");
        assert!(error.contains("overflows bytes"), "{error}");
        let boundary = format!("VmHWM:\t {} kB\n", u64::MAX / 1024);
        assert_eq!(
            parse_status_field(&boundary, "VmHWM:"),
            Ok((u64::MAX / 1024) * 1024)
        );
    }
}
