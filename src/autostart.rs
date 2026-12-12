//! "Start with Windows": a REG_SZ value `blurwall` under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` holding the quoted path of this exe.

use std::path::Path;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE,
};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("blurwall");

/// Does a Run-key value (e.g. `"C:\x\blurwall.exe" --flag`) launch `exe`? Case-insensitive.
fn matches_exe(reg_value: &str, exe: &Path) -> bool {
    let v = reg_value.trim();
    let path = if let Some(rest) = v.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        // Unquoted: accept the whole value, or the value minus trailing arguments.
        let exe_s = exe.to_string_lossy();
        if v.to_lowercase().starts_with(&exe_s.to_lowercase()) {
            return true;
        }
        v
    };
    path.eq_ignore_ascii_case(&exe.to_string_lossy())
}

/// Is the Run value set to *this* exe?
pub fn is_enabled() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut key = HKEY::default();
    // SAFETY: valid static key name and out pointer.
    let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_QUERY_VALUE, &mut key) };
    if r != ERROR_SUCCESS {
        return false;
    }
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let mut ty = REG_VALUE_TYPE(0);
    // SAFETY: buf is valid for `size` bytes; key is open.
    let r = unsafe {
        RegQueryValueExW(
            key,
            VALUE_NAME,
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
    };
    // SAFETY: key was opened above.
    let _ = unsafe { RegCloseKey(key) };
    if r != ERROR_SUCCESS || ty != REG_SZ {
        return false;
    }
    let len = ((size as usize) / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]);
    matches_exe(s.trim_end_matches('\0'), &exe)
}

/// Write or delete the Run value.
pub fn set_enabled(on: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut key = HKEY::default();
    // SAFETY: valid static key name and out pointer; creates the key if missing.
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if r != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW failed: {}", r.0));
    }
    let result = if on {
        let value = format!("\"{}\"", exe.display());
        let mut wide: Vec<u16> = value.encode_utf16().collect();
        wide.push(0);
        // SAFETY: reinterpreting the u16 buffer as bytes for the call's duration.
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        // SAFETY: key is open with KEY_SET_VALUE.
        let r = unsafe { RegSetValueExW(key, VALUE_NAME, None, REG_SZ, Some(bytes)) };
        if r == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("RegSetValueExW failed: {}", r.0))
        }
    } else {
        // SAFETY: key is open with KEY_SET_VALUE.
        let r = unsafe { RegDeleteValueW(key, VALUE_NAME) };
        if r == ERROR_SUCCESS || r == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("RegDeleteValueW failed: {}", r.0))
        }
    };
    // SAFETY: key was opened above.
    let _ = unsafe { RegCloseKey(key) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exe_cases() {
        let exe = Path::new(r"C:\Apps\blurwall.exe");
        assert!(matches_exe(r#""C:\Apps\blurwall.exe""#, exe));
        assert!(matches_exe(r#""c:\apps\BLURWALL.EXE" --tray"#, exe));
        assert!(matches_exe(r"C:\Apps\blurwall.exe", exe));
        assert!(matches_exe(r"  C:\Apps\blurwall.exe -x", exe));
        assert!(!matches_exe(r#""C:\Other\blurwall.exe""#, exe));
        assert!(!matches_exe("", exe));
    }
}
