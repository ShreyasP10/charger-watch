//! Per-user "Start with Windows" via HKCU\...\Run (no admin needed).

use windows::Win32::Foundation::HKEY;
use windows::Win32::System::Registry::*;
use windows::core::PCWSTR;

const VALUE_NAME: &str = "ChargerWatch";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn run_key_path() -> Vec<u16> {
    wide(r"Software\Microsoft\Windows\CurrentVersion\Run")
}

pub fn enabled() -> bool {
    unsafe {
        let path = run_key_path();
        let name = wide(VALUE_NAME);
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        )
        .is_ok()
        {
            let mut kind = REG_VALUE_TYPE::default();
            let result = RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                None,
                None,
            );
            let _ = RegCloseKey(key);
            result.is_ok()
        } else {
            false
        }
    }
}

pub fn set_enabled(on: bool) -> bool {
    unsafe {
        let path = run_key_path();
        let name = wide(VALUE_NAME);
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            KEY_READ | KEY_SET_VALUE,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let result = if on {
            let Some(exe) = std::env::current_exe().ok() else {
                let _ = RegCloseKey(key);
                return false;
            };
            let value = format!("\"{}\"", exe.display());
            let bytes: Vec<u8> = value
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(|unit| unit.to_le_bytes())
                .collect();
            RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&bytes)).is_ok()
        } else {
            // Deleting a missing value is success for our purposes.
            let status = RegDeleteValueW(key, PCWSTR(name.as_ptr()));
            status.is_ok() || status == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
        };
        let _ = RegCloseKey(key);
        result
    }
}

/// Reads a DWORD from HKCU (falls back to None) — used for theme detection.
pub fn reg_get_dword(subkey: &str, name: &str) -> Option<u32> {
    unsafe {
        let path = wide(subkey);
        let value_name = wide(name);
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return None;
        }
        let mut buffer = [0u8; 4];
        let mut size = buffer.len() as u32;
        let mut kind = REG_VALUE_TYPE::default();
        let result = RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut kind),
            Some(buffer.as_mut_ptr()),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if result.is_ok() && size == 4 {
            Some(u32::from_le_bytes(buffer))
        } else {
            None
        }
    }
}
