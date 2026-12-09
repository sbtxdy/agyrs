//! Canonical execution runtime enum and metadata helpers.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Supported command execution runtimes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    #[default]
    Bash,
    Pwsh,
    Python,
}

impl Runtime {
    /// Canonical lowercase runtime identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Pwsh => "pwsh",
            Self::Python => "python",
        }
    }

    /// Parse a runtime name (`bash`, `pwsh`, `python`), ignoring ASCII case and surrounding whitespace.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Some(Self::Bash),
            "pwsh" => Some(Self::Pwsh),
            "python" => Some(Self::Python),
            _ => None,
        }
    }

    /// Returns `true` when this runtime honors the `login` flag (`-lc`).
    pub const fn supports_login(self) -> bool {
        matches!(self, Self::Bash)
    }

    /// Human-readable runtime label used in startup diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bash => "Bash",
            Self::Pwsh => "pwsh",
            Self::Python => "python",
        }
    }

    /// Configuration variable or search setting that locates this runtime.
    pub const fn setting_name(self) -> &'static str {
        match self {
            Self::Bash => "AGYRS_BASH",
            Self::Pwsh | Self::Python => "PATH",
        }
    }

    /// CLI diagnostic command suggested in error hints for this runtime.
    pub const fn doctor_command(self) -> &'static str {
        "agyrs doctor --json"
    }
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_formats_and_serializes_runtimes() {
        assert_eq!(Runtime::default(), Runtime::Bash);
        assert_eq!(Runtime::parse("bash"), Some(Runtime::Bash));
        assert_eq!(Runtime::parse(" PWSH "), Some(Runtime::Pwsh));
        assert_eq!(Runtime::parse("Python"), Some(Runtime::Python));
        assert_eq!(Runtime::parse("wsl"), None);
        assert_eq!(Runtime::parse("cmd"), None);
        assert_eq!(Runtime::parse("toString"), None);
        assert_eq!(Runtime::parse("__proto__"), None);

        for rt in [Runtime::Bash, Runtime::Pwsh, Runtime::Python] {
            let json = serde_json::to_string(&rt).unwrap();
            let roundtrip: Runtime = serde_json::from_str(&json).unwrap();
            assert_eq!(roundtrip, rt);
            assert_eq!(format!("{rt}"), rt.as_str());
        }

        assert!(Runtime::Bash.supports_login());
        assert!(!Runtime::Pwsh.supports_login());
        assert!(!Runtime::Python.supports_login());

        assert_eq!(Runtime::Bash.doctor_command(), "agyrs doctor --json");
        assert_eq!(Runtime::Pwsh.doctor_command(), "agyrs doctor --json");
        assert_eq!(Runtime::Python.doctor_command(), "agyrs doctor --json");
    }
}
