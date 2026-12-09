//! Native Windows ANSI and OEM system code-page queries (`GetACP` / `GetOEMCP`).

use windows_sys::Win32::Globalization::{GetACP, GetOEMCP};

/// Active Windows ANSI (`GetACP`) and console OEM (`GetOEMCP`) code-page identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsCodePages {
    pub ansi: u32,
    pub oem: u32,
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

/// Queries both the active ANSI (`GetACP`) and OEM (`GetOEMCP`) code pages.
pub fn system_code_pages() -> WindowsCodePages {
    WindowsCodePages {
        ansi: active_code_page(),
        oem: oem_code_page(),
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
    }
}
