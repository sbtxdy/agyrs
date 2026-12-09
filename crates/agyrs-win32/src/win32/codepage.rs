//! Native Windows ANSI, OEM, and console output system code-page queries
//! (`GetACP` / `GetOEMCP` / `GetConsoleOutputCP`).

use windows_sys::Win32::Globalization::{GetACP, GetOEMCP};
use windows_sys::Win32::System::Console::GetConsoleOutputCP;

/// Active Windows ANSI (`GetACP`), OEM (`GetOEMCP`), and console output (`GetConsoleOutputCP`)
/// code-page identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsCodePages {
    pub ansi: u32,
    pub oem: u32,
    pub console_output: u32,
}

/// Returns the system's active Windows ANSI code page (`GetACP`).
pub(super) fn active_code_page() -> u32 {
    // SAFETY: `GetACP` takes no arguments and returns the current ANSI code-page identifier.
    unsafe { GetACP() }
}

/// Returns the system's active Windows OEM console code page (`GetOEMCP`).
fn oem_code_page() -> u32 {
    // SAFETY: `GetOEMCP` takes no arguments and returns the current OEM code-page identifier.
    unsafe { GetOEMCP() }
}

/// Returns the current console output code page (`GetConsoleOutputCP`), or `0` when detached.
fn console_output_code_page() -> u32 {
    // SAFETY: `GetConsoleOutputCP` takes no arguments and returns the current console output code-page identifier, or `0` when detached.
    unsafe { GetConsoleOutputCP() }
}

/// Queries the active ANSI (`GetACP`), OEM (`GetOEMCP`), and console output
/// (`GetConsoleOutputCP`) code pages.
pub fn system_code_pages() -> WindowsCodePages {
    WindowsCodePages {
        ansi: active_code_page(),
        oem: oem_code_page(),
        console_output: console_output_code_page(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_code_pages_return_nonzero_ansi_and_oem() {
        let cps = system_code_pages();
        assert!(cps.ansi > 0, "GetACP must return a positive code page");
        assert!(cps.oem > 0, "GetOEMCP must return a positive code page");
        assert_eq!(cps.ansi, active_code_page());
        assert_eq!(cps.oem, oem_code_page());
        assert_eq!(cps.console_output, console_output_code_page());
    }
}
