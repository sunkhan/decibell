//! Reading the regional settings from the operating system, once.
//!
//! - Linux and the other Unixes (macOS included): the locale the environment names, per category
//!   as glibc resolves it (`LC_ALL`, else `LC_TIME` / `LC_NUMERIC`, else `LANG`), read through
//!   `newlocale` + `nl_langinfo_l` on a private locale object: never `setlocale`, which is
//!   process-wide and not thread-safe. A C / POSIX locale is "no preference" (see
//!   [`super::Regional::neutral`]); a locale that isn't installed is too.
//! - Windows: the user's format settings (`GetLocaleInfoEx(LOCALE_NAME_USER_DEFAULT, …)`), custom
//!   overrides included.

use super::Regional;

/// The locale name glibc resolves for `category`: `LC_ALL`, else the category, else `LANG`, else
/// C (an empty variable counts as unset).
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub(crate) fn locale_name(category: &str, var: &dyn Fn(&str) -> Option<String>) -> String {
    ["LC_ALL", category, "LANG"]
        .iter()
        .find_map(|name| var(name).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "C".into())
}

/// C, POSIX and their variants (`C.UTF-8`): no regional preference.
pub fn is_c_locale(name: &str) -> bool {
    name == "C" || name == "POSIX" || name.starts_with("C.") || name.starts_with("C@") || name.starts_with("POSIX.")
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn read() -> Regional {
    let var = |name: &str| std::env::var(name).ok();
    let time_name = locale_name("LC_TIME", &var);
    let numeric_name = locale_name("LC_NUMERIC", &var);
    let time = (!is_c_locale(&time_name)).then(|| unix::Locale::open(libc::LC_TIME_MASK)).flatten();
    let numeric = (!is_c_locale(&numeric_name)).then(|| unix::Locale::open(libc::LC_NUMERIC_MASK)).flatten();
    if time.is_none() && !is_c_locale(&time_name) {
        log::info!("[regional] LC_TIME {time_name:?} is not installed: no regional preference for dates and times");
    }
    if numeric.is_none() && !is_c_locale(&numeric_name) {
        log::info!("[regional] LC_NUMERIC {numeric_name:?} is not installed: no regional preference for numbers");
    }
    let time = time.map(|locale| unix::TimeData {
        d_fmt: locale.info(libc::D_FMT),
        t_fmt: locale.info(libc::T_FMT),
        t_fmt_ampm: locale.info(libc::T_FMT_AMPM),
        first_weekday: locale.first_weekday(&time_name),
    });
    let numeric = numeric.map(|locale| unix::NumericData {
        thousep: locale.info(libc::THOUSEP),
        radix: locale.info(libc::RADIXCHAR),
        grouping: locale.grouping(),
    });
    Regional::from_posix(super::Posix {
        time_locale: &time_name,
        numeric_locale: &numeric_name,
        d_fmt: time.as_ref().map(|t| t.d_fmt.as_str()),
        t_fmt: time.as_ref().map_or("", |t| t.t_fmt.as_str()),
        t_fmt_ampm: time.as_ref().map_or("", |t| t.t_fmt_ampm.as_str()),
        first_weekday: time.as_ref().and_then(|t| t.first_weekday),
        thousep: numeric.as_ref().map_or("", |n| n.thousep.as_str()),
        radix: numeric.as_ref().map_or(".", |n| n.radix.as_str()),
        grouping: numeric.as_ref().map_or(&[][..], |n| n.grouping.as_slice()),
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
mod unix {
    use std::ffi::CStr;

    use chrono::Weekday;

    pub struct TimeData {
        pub d_fmt: String,
        pub t_fmt: String,
        pub t_fmt_ampm: String,
        pub first_weekday: Option<Weekday>,
    }

    pub struct NumericData {
        pub thousep: String,
        pub radix: String,
        pub grouping: Vec<u8>,
    }

    // macOS has `nl_langinfo_l` (xlocale) but the libc crate doesn't declare it there.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    unsafe extern "C" {
        fn nl_langinfo_l(item: libc::nl_item, locale: libc::locale_t) -> *mut libc::c_char;
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    use libc::nl_langinfo_l;

    /// A private locale object for one category, resolved from the environment as `setlocale(…,
    /// "")` would, without touching the process's locale.
    pub struct Locale(libc::locale_t);

    impl Drop for Locale {
        fn drop(&mut self) {
            // SAFETY: made by `newlocale`, freed once.
            unsafe { libc::freelocale(self.0) };
        }
    }

    impl Locale {
        pub fn open(mask: libc::c_int) -> Option<Locale> {
            // SAFETY: a NUL-terminated name; a null base asks for a new object. Null on failure
            // (the named locale isn't installed).
            let handle = unsafe { libc::newlocale(mask, c"".as_ptr(), std::ptr::null_mut()) };
            // Never a `Locale` around null: its drop would free it.
            if handle.is_null() { None } else { Some(Locale(handle)) }
        }

        fn raw(&self, item: libc::nl_item) -> *const libc::c_char {
            // SAFETY: a live locale object; the result points into its data (valid while it lives).
            unsafe { nl_langinfo_l(item, self.0) }
        }

        /// A string item, as UTF-8 (lossily for a legacy single-byte locale's separators).
        pub fn info(&self, item: libc::nl_item) -> String {
            let raw = self.raw(item);
            if raw.is_null() {
                return String::new();
            }
            // SAFETY: nl_langinfo_l returns a NUL-terminated string.
            unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned()
        }

        /// `GROUPING`'s bytes (glibc: `_NL_ITEM(LC_NUMERIC, 2)`).
        pub fn grouping(&self) -> Vec<u8> {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                const GROUPING: libc::nl_item = 0x10002;
                let raw = self.raw(GROUPING);
                if raw.is_null() {
                    return Vec::new();
                }
                // SAFETY: a NUL-terminated byte string.
                unsafe { CStr::from_ptr(raw) }.to_bytes().to_vec()
            }
            #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
            {
                vec![3]
            }
        }

        /// glibc's first day of the week: `week` gives a reference date (`_NL_TIME_WEEK_1STDAY`,
        /// e.g. 19971130, a Sunday) and `first_weekday` (`_NL_TIME_FIRST_WEEKDAY`) counts from it,
        /// 1 being that date's weekday. en_US: `week 7;19971130;1`, no `first_weekday` (1) →
        /// Sunday; de_DE: `first_weekday 2` → Monday. Elsewhere (macOS has no such item): the
        /// region's custom.
        pub fn first_weekday(&self, name: &str) -> Option<Weekday> {
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                let _ = name;
                const WEEK_1STDAY: libc::nl_item = 0x20066;
                const FIRST_WEEKDAY: libc::nl_item = 0x20068;
                // A word item: the value is in the pointer's bits (the union glibc returns it
                // in), its low 32 bits on a little-endian machine.
                let word = self.raw(WEEK_1STDAY) as usize as u64;
                #[cfg(target_endian = "little")]
                let reference = word as u32;
                #[cfg(target_endian = "big")]
                let reference = (word >> 32) as u32;
                let first = self.raw(FIRST_WEEKDAY);
                let offset = if first.is_null() {
                    1
                } else {
                    // SAFETY: a byte item points at its byte.
                    unsafe { *first as u8 }
                };
                super::super::glibc_first_weekday(reference, offset)
            }
            #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
            {
                Some(super::super::region_first_weekday(name))
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn read() -> Regional {
    macos::read_system()
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, c_char, c_void};

    use super::{Regional, super::MacosSettings};

    type CFTypeRef = *const c_void;
    type CFLocaleRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDateFormatterRef = *const c_void;
    type CFCalendarRef = *const c_void;
    type CFIndex = isize;

    const K_CF_DATE_FORMATTER_NO_STYLE: CFIndex = 0;
    const K_CF_DATE_FORMATTER_SHORT_STYLE: CFIndex = 1;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFLocaleDecimalSeparator: CFStringRef;
        static kCFLocaleGroupingSeparator: CFStringRef;

        fn CFLocaleCopyCurrent() -> CFLocaleRef;
        fn CFLocaleGetIdentifier(locale: CFLocaleRef) -> CFStringRef;
        fn CFLocaleGetValue(locale: CFLocaleRef, key: CFStringRef) -> CFTypeRef;

        fn CFDateFormatterCreate(
            allocator: CFTypeRef,
            locale: CFLocaleRef,
            date_style: CFIndex,
            time_style: CFIndex,
        ) -> CFDateFormatterRef;
        fn CFDateFormatterGetFormat(formatter: CFDateFormatterRef) -> CFStringRef;

        fn CFCalendarCopyCurrent() -> CFCalendarRef;
        fn CFCalendarGetFirstWeekday(calendar: CFCalendarRef) -> CFIndex;

        fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: u32,
        ) -> u8;

        fn CFRelease(cf: CFTypeRef);
    }

    struct OwnedCf(CFTypeRef);

    impl OwnedCf {
        fn new(ptr: CFTypeRef) -> Option<Self> {
            (!ptr.is_null()).then_some(Self(ptr))
        }
        fn as_ptr(&self) -> CFTypeRef {
            self.0
        }
    }

    impl Drop for OwnedCf {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a non-null CoreFoundation object owned by this guard.
            unsafe { CFRelease(self.0) };
        }
    }

    fn cf_string_to_rust(s: CFStringRef) -> Option<String> {
        if s.is_null() {
            return None;
        }
        // SAFETY: `s` is a valid non-null CFStringRef.
        let len = unsafe { CFStringGetLength(s) };
        let max_bytes = unsafe { CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) } + 1;
        if max_bytes <= 0 {
            return None;
        }
        let mut buf = vec![0u8; max_bytes as usize];
        let ok = unsafe {
            CFStringGetCString(
                s,
                buf.as_mut_ptr().cast::<c_char>(),
                max_bytes,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: `CFStringGetCString` writes a NUL-terminated UTF-8 string on success.
        let cstr = unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) };
        Some(cstr.to_string_lossy().into_owned())
    }

    pub fn read_system() -> Regional {
        // SAFETY: CoreFoundation Copy/Create calls are thread-safe and owned by `OwnedCf`.
        let Some(locale) = OwnedCf::new(unsafe { CFLocaleCopyCurrent() }) else {
            return Regional::neutral();
        };
        let locale_id = cf_string_to_rust(unsafe { CFLocaleGetIdentifier(locale.as_ptr()) })
            .unwrap_or_default();

        let short_date = OwnedCf::new(unsafe {
            CFDateFormatterCreate(
                std::ptr::null(),
                locale.as_ptr(),
                K_CF_DATE_FORMATTER_SHORT_STYLE,
                K_CF_DATE_FORMATTER_NO_STYLE,
            )
        })
        .and_then(|fmt| cf_string_to_rust(unsafe { CFDateFormatterGetFormat(fmt.as_ptr()) }));

        let short_time = OwnedCf::new(unsafe {
            CFDateFormatterCreate(
                std::ptr::null(),
                locale.as_ptr(),
                K_CF_DATE_FORMATTER_NO_STYLE,
                K_CF_DATE_FORMATTER_SHORT_STYLE,
            )
        })
        .and_then(|fmt| cf_string_to_rust(unsafe { CFDateFormatterGetFormat(fmt.as_ptr()) }));

        let first_weekday_cf = OwnedCf::new(unsafe { CFCalendarCopyCurrent() })
            .map(|cal| unsafe { CFCalendarGetFirstWeekday(cal.as_ptr()) as i64 });

        let decimal = cf_string_to_rust(unsafe {
            CFLocaleGetValue(locale.as_ptr(), kCFLocaleDecimalSeparator)
        })
        .unwrap_or_else(|| ".".into());

        let grouping = cf_string_to_rust(unsafe {
            CFLocaleGetValue(locale.as_ptr(), kCFLocaleGroupingSeparator)
        })
        .unwrap_or_default();

        Regional::from_macos(MacosSettings {
            locale_id: &locale_id,
            short_date: short_date.as_deref(),
            short_time: short_time.as_deref(),
            first_weekday_cf,
            grouping: &grouping,
            decimal: &decimal,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::regional::Date;
        use crate::stores::settings::TimeFormat;

        #[test]
        fn reads_live_macos_system_settings() {
            let r = read_system();
            let d = Date::new(2026, 11, 7);
            assert!(!r.short_date(d).is_empty());
            assert!(!r.time(14, 32, TimeFormat::Auto).is_empty());
            assert!(!r.decimal(1234.5, 1).is_empty());
        }

        #[test]
        fn parses_icu_short_date_and_time_patterns() {
            // German macOS: `dd.MM.yy` or `dd.MM.y`, `HH:mm`, Monday first (`2`).
            let de = Regional::from_macos(MacosSettings {
                locale_id: "de_DE",
                short_date: Some("dd.MM.y"),
                short_time: Some("HH:mm"),
                first_weekday_cf: Some(2),
                grouping: ".",
                decimal: ",",
            });
            assert_eq!(de.short_date(Date::new(2026, 11, 7)), "07.11.2026");
            assert_eq!(de.time(14, 32, TimeFormat::Auto), "14:32");
            assert_eq!(de.first_weekday(), chrono::Weekday::Mon);
            assert_eq!(de.decimal(1234567.5, 1), "1.234.567,5");

            // US macOS: `M/d/yy`, `h:mm a`, Sunday first (`1`).
            let us = Regional::from_macos(MacosSettings {
                locale_id: "en_US",
                short_date: Some("M/d/yy"),
                short_time: Some("h:mm a"),
                first_weekday_cf: Some(1),
                grouping: ",",
                decimal: ".",
            });
            assert_eq!(us.short_date(Date::new(2026, 11, 7)), "11/7/26");
            assert_eq!(us.time(14, 32, TimeFormat::Auto), "2:32 PM");
            assert_eq!(us.first_weekday(), chrono::Weekday::Sun);
            assert_eq!(us.decimal(1234567.5, 1), "1,234,567.5");
        }
    }
}

#[cfg(windows)]
pub(crate) fn read() -> Regional {
    use self::win32::*;
    let short_date = info(LOCALE_SSHORTDATE);
    let time = info(LOCALE_SSHORTTIME).filter(|v| v.contains(['h', 'H'])).or_else(|| info(LOCALE_STIMEFORMAT));
    let itime = info(LOCALE_ITIME);
    let first_day = info(LOCALE_IFIRSTDAYOFWEEK);
    let thousand = info(LOCALE_STHOUSAND).unwrap_or_default();
    let decimal = info(LOCALE_SDECIMAL).unwrap_or_else(|| ".".into());
    let grouping = info(LOCALE_SGROUPING).unwrap_or_else(|| "3;0".into());
    Regional::from_windows(super::WindowsSettings {
        short_date: short_date.as_deref(),
        time_format: time.as_deref(),
        itime: itime.as_deref(),
        first_day_of_week: first_day.as_deref(),
        thousand: &thousand,
        decimal: &decimal,
        grouping: &grouping,
    })
}

#[cfg(windows)]
mod win32 {
    // winnls.h. `LOCALE_NAME_USER_DEFAULT` is a null name: the user's settings, overrides included
    // (never `LOCALE_NOUSEROVERRIDE`).
    pub const LOCALE_SDECIMAL: u32 = 0x0000_000E;
    pub const LOCALE_STHOUSAND: u32 = 0x0000_000F;
    pub const LOCALE_SGROUPING: u32 = 0x0000_0010;
    pub const LOCALE_SSHORTDATE: u32 = 0x0000_001F;
    pub const LOCALE_ITIME: u32 = 0x0000_0023;
    pub const LOCALE_SSHORTTIME: u32 = 0x0000_0079;
    pub const LOCALE_STIMEFORMAT: u32 = 0x0000_1003;
    pub const LOCALE_IFIRSTDAYOFWEEK: u32 = 0x0000_100C;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocaleInfoEx(locale_name: *const u16, lc_type: u32, data: *mut u16, cch_data: i32) -> i32;
    }

    pub fn info(lc_type: u32) -> Option<String> {
        let mut buffer = [0u16; 128];
        // SAFETY: a null name is LOCALE_NAME_USER_DEFAULT; the buffer's length is passed in
        // characters. The result counts the terminating NUL; 0 is a failure.
        let written = unsafe { GetLocaleInfoEx(std::ptr::null(), lc_type, buffer.as_mut_ptr(), buffer.len() as i32) };
        if written <= 0 {
            return None;
        }
        let len = (written as usize).saturating_sub(1).min(buffer.len());
        Some(String::from_utf16_lossy(&buffer[..len]))
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn read() -> Regional {
    Regional::neutral()
}
