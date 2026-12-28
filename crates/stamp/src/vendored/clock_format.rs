use std::fmt;

/// Format of the 64-bit STAMP timestamps: NTP or PTP.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum ClockFormat {
    /// Network Time Protocol timestamp format (RFC 5905).
    #[default]
    #[serde(rename = "NTP")]
    NTP,
    /// Precision Time Protocol timestamp format (IEEE 1588).
    #[serde(rename = "PTP")]
    PTP,
}

impl fmt::Display for ClockFormat {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ClockFormat::NTP => write!(f, "NTP"),
            ClockFormat::PTP => write!(f, "PTP"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clock_format_display() {
        assert_eq!(ClockFormat::NTP.to_string(), "NTP");
        assert_eq!(ClockFormat::PTP.to_string(), "PTP");
    }
}
