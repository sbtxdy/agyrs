//! Windows code pages and the language of the system locale for legacy programs.

use windows_sys::Win32::Globalization::{GetACP, GetOEMCP, GetSystemDefaultLangID};
use windows_sys::Win32::System::Console::GetConsoleOutputCP;
use windows_sys::Win32::System::SystemServices::LANG_CHINESE;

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

fn chinese_locale_code_page(lang_id: u16) -> Option<u32> {
    // PRIMARYLANGID: the low ten bits identify the language; the high six bits identify the sublanguage.
    if u32::from(lang_id) & 0x03ff != LANG_CHINESE {
        return None;
    }
    let sublang = lang_id >> 10;
    // Traditional Chinese (zh-TW=0x0404, zh-HK=0x0c04, zh-MO=0x1404) uses CP950 (Big5);
    // Simplified Chinese (zh-CN=0x0804, zh-SG=0x1004) uses CP936 (GB18030).
    if matches!(sublang, 0x01 | 0x03 | 0x05) {
        Some(950)
    } else {
        Some(936)
    }
}

/// Legacy ANSI code page implied by a Chinese Windows system locale (`936` for Simplified,
/// `950` for Traditional), or `None` for non-Chinese locales.
pub fn chinese_system_locale_code_page() -> Option<u32> {
    // SAFETY: GetSystemDefaultLangID takes no arguments and returns a LANGID by value.
    chinese_locale_code_page(unsafe { GetSystemDefaultLangID() })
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
    fn chinese_system_locale_maps_simplified_and_traditional_code_pages() {
        for id in [0x0804, 0x1004] {
            assert_eq!(chinese_locale_code_page(id), Some(936), "0x{id:04x}");
        }
        for id in [0x0404, 0x0c04, 0x1404] {
            assert_eq!(chinese_locale_code_page(id), Some(950), "0x{id:04x}");
        }
        for id in [0, 0x0409, 0x0411, 0x0412, 0x0104] {
            assert_eq!(chinese_locale_code_page(id), None, "0x{id:04x}");
        }
    }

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
